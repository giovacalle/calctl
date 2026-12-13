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
    EKRecurrenceFrequency, EKRecurrenceRule, EKSource, EKSourceType, EKSpan, EKWeekday,
};
use objc2_foundation::{
    NSArray, NSDate, NSError, NSInteger, NSNumber, NSString, NSTimeZone, NSURL,
};

use crate::core::TEST_CALENDAR_PREFIX;
use crate::dates::date_midnight_in_tz;
use crate::protocol::ErrorBody;
use crate::rrule::{Freq, RRule, Until};
use crate::store::{
    Attendee, Availability, Calendar, CalendarStore, EventChanges, EventOccurrence, NewEvent,
    NewEventTiming, Organizer, SourceInfo, StoreError, WriteSpan, last_day_until,
    pick_test_calendar_source,
};

const PERMISSION_DENIED_MSG: &str = "Calendar full access is not granted. Run `calctl daemon install` and click Allow on the Mac's screen, or enable calctl in System Settings > Privacy & Security > Calendars.";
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

fn source_infos(sources: &[Retained<EKSource>]) -> Vec<SourceInfo> {
    sources
        .iter()
        .map(|s| SourceInfo {
            title: unsafe { s.title() }.to_string(),
            source_type: map_source_type(unsafe { s.sourceType() }).to_string(),
        })
        .collect()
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

fn weekday_code(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Monday => "MO",
        Weekday::Tuesday => "TU",
        Weekday::Wednesday => "WE",
        Weekday::Thursday => "TH",
        Weekday::Friday => "FR",
        Weekday::Saturday => "SA",
        Weekday::Sunday => "SU",
    }
}

/// Maps `EKRecurrenceRule::firstDayOfTheWeek` (`1=SU..7=SA`, `0=unset`) to an
/// RFC 5545 `WKST` token when it differs from the default (`0` unset or `2` Monday).
fn non_default_wkst_code(first_day: NSInteger) -> Option<&'static str> {
    match first_day {
        0 | 2 => None,
        1 => Some("SU"),
        3 => Some("TU"),
        4 => Some("WE"),
        5 => Some("TH"),
        6 => Some("FR"),
        7 => Some("SA"),
        _ => None,
    }
}

fn has_non_default_wkst(rule: &EKRecurrenceRule) -> bool {
    non_default_wkst_code(unsafe { rule.firstDayOfTheWeek() }).is_some()
}

fn extract_ek_int_list(
    arr: Option<Retained<NSArray<NSNumber>>>,
    min: NSInteger,
    max: NSInteger,
    allow_zero: bool,
) -> Option<Vec<NSInteger>> {
    let arr = arr?;
    let mut out = Vec::new();
    for num in arr.to_vec() {
        let val = num.integerValue();
        if (allow_zero || val != 0) && (min..=max).contains(&val) && !out.contains(&val) {
            out.push(val);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn format_int_list(vals: &[NSInteger]) -> String {
    vals.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn ek_rule_to_rrule_string(rule: &EKRecurrenceRule, all_day: bool) -> Option<String> {
    // EventKit keeps a saved all-day series' end as the floating end of the last day
    // (23:59:59 read as UTC), whatever zone it was written in.
    render_ek_rule(rule, all_day, &TimeZone::UTC)
}

/// Renders a rule not saved yet, whose all-day end was written by
/// [`all_day_rule_end`] as the end of the last day in `display_tz`.
fn unsaved_ek_rule_to_rrule_string(
    rule: &EKRecurrenceRule,
    all_day: bool,
    display_tz: &TimeZone,
) -> Option<String> {
    render_ek_rule(rule, all_day, display_tz)
}

/// Renders `rule` as RRULE text; an all-day end is the date of `endDate` in
/// `all_day_end_zone`.
fn render_ek_rule(
    rule: &EKRecurrenceRule,
    all_day: bool,
    all_day_end_zone: &TimeZone,
) -> Option<String> {
    let freq_str = match unsafe { rule.frequency() } {
        EKRecurrenceFrequency::Daily => "DAILY",
        EKRecurrenceFrequency::Weekly => "WEEKLY",
        EKRecurrenceFrequency::Monthly => "MONTHLY",
        EKRecurrenceFrequency::Yearly => "YEARLY",
        _ => return None,
    };

    let mut parts = vec![format!("FREQ={freq_str}")];

    let interval = u32::try_from(unsafe { rule.interval() }.max(1)).unwrap_or(1);
    if interval > 1 {
        parts.push(format!("INTERVAL={interval}"));
    }

    if let Some(arr) = unsafe { rule.daysOfTheWeek() } {
        let mut items: Vec<(NSInteger, Weekday)> = Vec::new();
        for item in arr.to_vec() {
            let wd = ek_to_weekday(unsafe { item.dayOfTheWeek() })?;
            let week_num = unsafe { item.weekNumber() };
            let entry = (week_num, wd);
            if !items.contains(&entry) {
                items.push(entry);
            }
        }
        if !items.is_empty() {
            if items.iter().all(|(wn, _)| *wn == 0) {
                items.sort_by_key(|(_, wd)| wd.to_monday_zero_offset());
            }
            let toks: Vec<String> = items
                .iter()
                .map(|&(wn, wd)| {
                    if wn == 0 {
                        weekday_code(wd).to_string()
                    } else {
                        format!("{wn}{}", weekday_code(wd))
                    }
                })
                .collect();
            parts.push(format!("BYDAY={}", toks.join(",")));
        }
    }

    if let Some(mdays) = extract_ek_int_list(unsafe { rule.daysOfTheMonth() }, -31, 31, false) {
        parts.push(format!("BYMONTHDAY={}", format_int_list(&mdays)));
    }

    if let Some(ydays) = extract_ek_int_list(unsafe { rule.daysOfTheYear() }, -366, 366, false) {
        parts.push(format!("BYYEARDAY={}", format_int_list(&ydays)));
    }

    if let Some(weeks) = extract_ek_int_list(unsafe { rule.weeksOfTheYear() }, -53, 53, false) {
        parts.push(format!("BYWEEKNO={}", format_int_list(&weeks)));
    }

    if let Some(months) = extract_ek_int_list(unsafe { rule.monthsOfTheYear() }, 1, 12, false) {
        parts.push(format!("BYMONTH={}", format_int_list(&months)));
    }

    if let Some(setpos) = extract_ek_int_list(unsafe { rule.setPositions() }, -366, 366, false) {
        parts.push(format!("BYSETPOS={}", format_int_list(&setpos)));
    }

    if let Some(end) = unsafe { rule.recurrenceEnd() } {
        let occ_count = unsafe { end.occurrenceCount() };
        if occ_count > 0 {
            parts.push(format!("COUNT={occ_count}"));
        } else if let Some(end_date) = unsafe { end.endDate() } {
            let ts = nsdate_to_timestamp(&end_date).ok()?;
            if all_day {
                let d = all_day_end_zone.to_datetime(ts).date();
                parts.push(format!(
                    "UNTIL={:04}{:02}{:02}",
                    d.year(),
                    d.month(),
                    d.day()
                ));
            } else {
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

    if let Some(wkst) = non_default_wkst_code(unsafe { rule.firstDayOfTheWeek() }) {
        parts.push(format!("WKST={wkst}"));
    }

    Some(parts.join(";"))
}

/// Converts an `EKRecurrenceRule` to a v1 `RRule` only when every populated
/// EventKit component fits losslessly in the v1 subset: `ek_rule_to_rrule_string`
/// renders every component, and `RRule::parse` rejects the ones v1 does not
/// support (`WKST`, ordinal `BYDAY`, `BYYEARDAY`, `BYWEEKNO`, `BYMONTH`, `BYSETPOS`).
/// Values EventKit should never hold are dropped while rendering rather than
/// rejected: zero or out-of-range list entries, and a `firstDayOfTheWeek` outside
/// `0..=7`, which counts as the default week start.
fn ek_rule_to_v1_rrule(rule: &EKRecurrenceRule, all_day: bool) -> Option<RRule> {
    let raw = ek_rule_to_rrule_string(rule, all_day)?;
    RRule::parse(&raw).ok()
}

/// Copies every component of an existing `EKRecurrenceRule`, applying only the
/// requested `daysOfTheWeek` or `recurrenceEnd` overrides. Refuses rules with a
/// non-default `WKST`, because EventKit's initializer cannot preserve `firstDayOfTheWeek`.
fn clone_ek_rule_with(
    orig: &EKRecurrenceRule,
    days_override: Option<Option<&NSArray<EKRecurrenceDayOfWeek>>>,
    end_override: Option<Option<&EKRecurrenceEnd>>,
) -> Result<Retained<EKRecurrenceRule>, StoreError> {
    if has_non_default_wkst(orig) {
        return Err(StoreError::InvalidInput(
            "cannot modify recurrence rule with non-default WKST; specify `--repeat` explicitly"
                .to_string(),
        ));
    }

    let freq = unsafe { orig.frequency() };
    let interval = unsafe { orig.interval() };
    let orig_days = unsafe { orig.daysOfTheWeek() };
    let orig_month_days = unsafe { orig.daysOfTheMonth() };
    let orig_months = unsafe { orig.monthsOfTheYear() };
    let orig_weeks_of_year = unsafe { orig.weeksOfTheYear() };
    let orig_days_of_year = unsafe { orig.daysOfTheYear() };
    let orig_set_positions = unsafe { orig.setPositions() };
    let orig_end = unsafe { orig.recurrenceEnd() };

    let days_ref = match days_override {
        Some(opt) => opt,
        None => orig_days.as_deref(),
    };
    let end_ref = match end_override {
        Some(opt) => opt,
        None => orig_end.as_deref(),
    };

    let cloned = unsafe {
        EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
            EKRecurrenceRule::alloc(),
            freq,
            interval,
            days_ref,
            orig_month_days.as_deref(),
            orig_months.as_deref(),
            orig_weeks_of_year.as_deref(),
            orig_days_of_year.as_deref(),
            orig_set_positions.as_deref(),
            end_ref,
        )
    };
    Ok(cloned)
}

/// The end `rrule_to_ek_rule` writes for a date-only `UNTIL` of `last_day`: the end of
/// that day in `display_tz`, which EventKit stores for an all-day series as the
/// floating end of the day.
fn all_day_rule_end(
    last_day: Date,
    display_tz: &TimeZone,
) -> Result<Retained<EKRecurrenceEnd>, StoreError> {
    let end_ts = display_tz
        .to_timestamp(last_day.at(23, 59, 59, 0))
        .map_err(|e| {
            StoreError::InvalidInput(format!("cannot resolve UNTIL date {last_day}: {e}"))
        })?;
    Ok(unsafe { EKRecurrenceEnd::recurrenceEndWithEndDate(&timestamp_to_nsdate(end_ts)) })
}

/// Re-expresses the date-based end of a rule kept from a series with schedule `old`
/// for a series that is now all-day (`is_all_day`) or timed, keeping the last day.
/// EventKit keeps an all-day series' end as the floating end of its last day
/// (23:59:59 read as UTC) and a timed series' end as an instant. Saving the stored
/// floating value again, or a timed instant on an all-day series, moves the last
/// occurrence by up to a day, so every rule kept from an all-day series, or switched
/// from timed to all-day, gets its end written the way `rrule_to_ek_rule` writes a
/// date-only `UNTIL`. A timed series' last day is the day of its last occurrence: the
/// day before the end's date when the end falls earlier in the day than the series
/// starts, as after a future split. Timed to timed keeps the instant.
///
/// `planned` is the rule the update already plans to set, or `None` when it keeps the
/// series' rule (`orig_rules`) as is. Returns the rule to set, or `None` to keep it.
/// A series with more than one rule, or a rule with a non-default `WKST`, is left
/// alone and keeps its old end: EventKit cannot rebuild such a rule, and refusing
/// would block an update that otherwise succeeds.
fn refit_rule_end(
    planned: Option<Retained<EKRecurrenceRule>>,
    orig_rules: Option<&NSArray<EKRecurrenceRule>>,
    old: &EkSchedule,
    is_all_day: bool,
    display_tz: &TimeZone,
) -> Result<Option<Retained<EKRecurrenceRule>>, StoreError> {
    if matches!(old, EkSchedule::Timed { .. }) && !is_all_day {
        return Ok(planned);
    }
    let base = match &planned {
        Some(rule) => rule.clone(),
        None => match orig_rules.map(|rules| rules.to_vec()).as_deref() {
            Some([only]) => only.clone(),
            _ => return Ok(planned),
        },
    };
    if has_non_default_wkst(&base) {
        return Ok(planned);
    }
    let Some(end) = (unsafe { base.recurrenceEnd() }) else {
        return Ok(planned);
    };
    if unsafe { end.occurrenceCount() } > 0 {
        return Ok(planned);
    }
    let Some(end_date) = (unsafe { end.endDate() }) else {
        return Ok(planned);
    };
    let end_ts = nsdate_to_timestamp(&end_date)?;
    let last_day = match old {
        EkSchedule::AllDay { .. } => Some(TimeZone::UTC.to_datetime(end_ts).date()),
        EkSchedule::Timed { start, tz, .. } => {
            last_day_until(end_ts, tz.to_datetime(*start).time(), tz)
        }
    }
    .ok_or_else(|| {
        StoreError::InvalidInput(format!("cannot resolve the last day before UNTIL {end_ts}"))
    })?;
    let new_end = all_day_rule_end(last_day, display_tz)?;
    clone_ek_rule_with(&base, None, Some(Some(&new_end))).map(Some)
}

/// Ends the series `series_id` just before `target_occ_start` after a `FutureEvents`
/// split moved that occurrence and the later ones to a new series, the way the
/// in-memory store truncates it: a timed series ends 1 s before the split occurrence,
/// an all-day series on the day before it. EventKit's native split sets an end of its
/// own, which can drop the last day kept (an all-day series whose tail turns timed
/// keeps one day too few) and renders differently from the in-memory store.
///
/// A series with more than one rule, or a rule with a non-default `WKST`, keeps
/// EventKit's end, as in [`refit_rule_end`].
fn truncate_split_original(
    series_id: &str,
    target_occ_start: Timestamp,
    display_tz: &TimeZone,
) -> Result<(), StoreError> {
    let store = unsafe { EKEventStore::new() };
    let ns_id = NSString::from_str(series_id);
    let Some(orig) = (unsafe { store.eventWithIdentifier(&ns_id) }) else {
        return Ok(());
    };
    let all_day = unsafe { orig.isAllDay() };
    let rules = unsafe { orig.recurrenceRules() }
        .map(|rules| rules.to_vec())
        .unwrap_or_default();
    let [rule] = rules.as_slice() else {
        return Ok(());
    };
    if has_non_default_wkst(rule) {
        return Ok(());
    }
    let new_end = if all_day {
        let target_day = display_tz.to_datetime(target_occ_start).date();
        let last_day = target_day
            .yesterday()
            .map_err(|e| StoreError::InvalidInput(format!("cannot truncate series: {e}")))?;
        all_day_rule_end(last_day, display_tz)?
    } else {
        let before = target_occ_start
            .checked_sub(SignedDuration::from_secs(1))
            .map_err(|e| StoreError::InvalidInput(format!("cannot truncate series: {e}")))?;
        unsafe { EKRecurrenceEnd::recurrenceEndWithEndDate(&timestamp_to_nsdate(before)) }
    };
    let truncated = clone_ek_rule_with(rule, None, Some(Some(&new_end)))?;
    let expected = unsaved_ek_rule_to_rrule_string(&truncated, all_day, display_tz);
    if expected.is_none() || ek_rule_to_rrule_string(rule, all_day) == expected {
        return Ok(());
    }
    set_ek_recurrence_rule(&orig, Some(&truncated));
    unsafe { store.saveEvent_span_commit_error(&orig, EKSpan::FutureEvents, true) }.map_err(|e| {
        ns_error_to_store_error(
            "split saved, but failed to end the original series before it",
            &e,
        )
    })
}

fn shifted_days_for_ek_rule(
    orig: &EKRecurrenceRule,
    wd_shift: Option<(Weekday, Weekday)>,
) -> Result<Option<Retained<NSArray<EKRecurrenceDayOfWeek>>>, StoreError> {
    let Some((old_wd, new_wd)) = wd_shift else {
        return Ok(None);
    };
    let Some(orig_days) = (unsafe { orig.daysOfTheWeek() }) else {
        return Ok(None);
    };
    let items = orig_days.to_vec();
    if items.is_empty() {
        return Ok(None);
    }
    if items.iter().any(|d| unsafe { d.weekNumber() } != 0) {
        return Err(StoreError::InvalidInput(
            "cannot automatically shift weekday on a recurrence rule with ordinal BYDAY; specify `--repeat` explicitly"
                .to_string(),
        ));
    }
    if items.len() == 1 && ek_to_weekday(unsafe { items[0].dayOfTheWeek() }) == Some(old_wd) {
        let new_day = unsafe { EKRecurrenceDayOfWeek::dayOfWeek(weekday_to_ek(new_wd)) };
        return Ok(Some(NSArray::from_retained_slice(&[new_day])));
    }
    Ok(None)
}

fn plan_future_ek_rule(
    orig_rules: Option<&NSArray<EKRecurrenceRule>>,
    changes_recurrence: &Option<Option<String>>,
    master_sched: &EkSchedule,
    target_occ_start: Timestamp,
    wd_shift: Option<(Weekday, Weekday)>,
    display_tz: &TimeZone,
) -> Result<Option<Retained<EKRecurrenceRule>>, StoreError> {
    match changes_recurrence {
        Some(None) => Err(StoreError::InvalidInput(
            "`--no-repeat` requires `--span all`".to_string(),
        )),
        Some(Some(raw)) => {
            let parsed = RRule::parse(raw).map_err(StoreError::InvalidInput)?;
            Ok(Some(rrule_to_ek_rule(&parsed, display_tz)?))
        }
        None => {
            let Some(arr) = orig_rules else {
                return Ok(None);
            };
            let rules = arr.to_vec();
            let Some(orig) = rules.first() else {
                return Ok(None);
            };

            let total_count = unsafe { orig.recurrenceEnd() }
                .map(|end| unsafe { end.occurrenceCount() })
                .unwrap_or(0);
            let has_count = total_count > 0;
            let days_override = shifted_days_for_ek_rule(orig, wd_shift)?;

            if !has_count && days_override.is_none() {
                return Ok(None);
            }
            if rules.len() > 1 {
                return Err(StoreError::InvalidInput(
                    "cannot modify recurrence on an event with multiple recurrence rules; specify `--repeat` explicitly"
                        .to_string(),
                ));
            }

            let end_override = if has_count {
                let all_day = matches!(master_sched, EkSchedule::AllDay { .. });
                let Some(v1_rule) = ek_rule_to_v1_rrule(orig, all_day) else {
                    return Err(StoreError::InvalidInput(
                        "cannot split COUNT-bounded recurrence rule outside the supported RRULE subset; specify `--repeat` explicitly"
                            .to_string(),
                    ));
                };
                let before_count = count_rule_occurrences_before(
                    &v1_rule,
                    master_sched,
                    target_occ_start,
                    display_tz,
                );
                let rem = total_count.saturating_sub(before_count);
                if rem == 0 {
                    return Err(StoreError::InvalidInput(
                        "no remaining occurrences for future span".to_string(),
                    ));
                }
                Some(Some(unsafe {
                    EKRecurrenceEnd::recurrenceEndWithOccurrenceCount(rem)
                }))
            } else {
                None
            };

            let cloned = clone_ek_rule_with(
                orig,
                days_override.as_deref().map(Some),
                end_override.as_ref().map(|opt| opt.as_deref()),
            )?;
            Ok(Some(cloned))
        }
    }
}

fn plan_all_ek_rule(
    orig_rules: Option<&NSArray<EKRecurrenceRule>>,
    changes_recurrence: &Option<Option<String>>,
    wd_shift: Option<(Weekday, Weekday)>,
    display_tz: &TimeZone,
) -> Result<Option<Option<Retained<EKRecurrenceRule>>>, StoreError> {
    match changes_recurrence {
        Some(None) => Ok(Some(None)),
        Some(Some(raw)) => {
            let parsed = RRule::parse(raw).map_err(StoreError::InvalidInput)?;
            Ok(Some(Some(rrule_to_ek_rule(&parsed, display_tz)?)))
        }
        None => {
            if wd_shift.is_none() {
                return Ok(None);
            }
            let Some(arr) = orig_rules else {
                return Ok(None);
            };
            let rules = arr.to_vec();
            let Some(orig) = rules.first() else {
                return Ok(None);
            };
            let Some(new_days) = shifted_days_for_ek_rule(orig, wd_shift)? else {
                return Ok(None);
            };
            if rules.len() > 1 {
                return Err(StoreError::InvalidInput(
                    "cannot shift weekday on an event with multiple recurrence rules; specify `--repeat` explicitly"
                        .to_string(),
                ));
            }
            let cloned = clone_ek_rule_with(orig, Some(Some(&new_days)), None)?;
            Ok(Some(Some(cloned)))
        }
    }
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
            .and_then(|rule| ek_rule_to_rrule_string(&rule, all_day))
    });
    if recurrence.is_none() && unsafe { ev.isDetached() } {
        let ns_id = NSString::from_str(&series_id);
        if let Some(master) = unsafe { store.eventWithIdentifier(&ns_id) } {
            recurrence = unsafe { master.recurrenceRules() }.and_then(|rules| {
                rules
                    .to_vec()
                    .into_iter()
                    .next()
                    .and_then(|rule| ek_rule_to_rrule_string(&rule, all_day))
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

    fn weekday(&self) -> Weekday {
        match self {
            EkSchedule::Timed { start, tz, .. } => tz.to_datetime(*start).weekday(),
            EkSchedule::AllDay { start_date, .. } => start_date.weekday(),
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
        set_ek_alarms(ev, mins_list);
    }
    Ok(())
}

/// Replaces every alarm on `ev`, including the calendar's default alert that EventKit adds
/// to all-day events. `setAlarms` also marks the default as deleted, so later schedule
/// changes do not bring it back; `addAlarm` would keep it next to the explicit alarms.
fn set_ek_alarms(ev: &EKEvent, mins_list: &[i64]) {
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

/// Builds an unsaved EventKit event from `event`, ready for `saveEvent`.
fn build_new_ek_event(
    store: &EKEventStore,
    cal: &EKCalendar,
    event: &NewEvent,
    display_tz: &TimeZone,
) -> Result<Retained<EKEvent>, StoreError> {
    let ek_ev = unsafe { EKEvent::eventWithEventStore(store) };
    unsafe {
        ek_ev.setCalendar(Some(cal));
        ek_ev.setTitle(Some(&NSString::from_str(&event.title)));
    }

    let sched = match event.timing {
        NewEventTiming::Timed { start, end } => EkSchedule::Timed {
            start,
            duration: end.duration_since(start),
            tz: display_tz.clone(),
            has_explicit_tz: true,
        },
        NewEventTiming::AllDay {
            start_date,
            day_count,
        } => EkSchedule::AllDay {
            start_date,
            day_count,
        },
    };
    write_ek_schedule(&ek_ev, &sched, display_tz)?;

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

    // No explicit alarms keeps the calendar's default alert.
    if !event.alarms.is_empty() {
        set_ek_alarms(&ek_ev, &event.alarms);
    }

    if let Some(raw_rrule) = &event.recurrence {
        let parsed = RRule::parse(raw_rrule).map_err(StoreError::InvalidInput)?;
        let ek_rule = rrule_to_ek_rule(&parsed, display_tz)?;
        unsafe { ek_ev.addRecurrenceRule(&ek_rule) };
    }

    Ok(ek_ev)
}

fn set_ek_recurrence_rule(ev: &EKEvent, rule: Option<&EKRecurrenceRule>) {
    unsafe { ev.setRecurrenceRules(None) };
    if let Some(r) = rule {
        unsafe { ev.addRecurrenceRule(r) };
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
            let cal = resolve_writable_calendar(&store, &event.calendar_id)?;

            let ek_ev = build_new_ek_event(&store, &cal, &event, display_tz)?;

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
                    let new_ek_rule = match &changes.recurrence {
                        Some(Some(raw)) => {
                            let parsed = RRule::parse(raw).map_err(StoreError::InvalidInput)?;
                            Some(Some(rrule_to_ek_rule(&parsed, display_tz)?))
                        }
                        Some(None) => Some(None),
                        None => None,
                    };

                    write_ek_schedule(&master, &new_sched, display_tz)?;
                    apply_ek_field_changes(&master, target_cal.as_deref(), &changes)?;
                    if let Some(rule_opt) = new_ek_rule {
                        set_ek_recurrence_rule(&master, rule_opt.as_deref());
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
                        let old_wd = target_sched.weekday();
                        let new_sched =
                            apply_ek_schedule_changes(&target_sched, &changes, display_tz)?;
                        let new_wd = new_sched.weekday();
                        let wd_shift = (new_wd != old_wd).then_some((old_wd, new_wd));

                        let orig_rules = unsafe { master.recurrenceRules() };
                        let mut tail_ek_rule = plan_future_ek_rule(
                            orig_rules.as_deref(),
                            &changes.recurrence,
                            &master_sched,
                            target_occ_start,
                            wd_shift,
                            display_tz,
                        )?;
                        if changes.recurrence.is_none() {
                            tail_ek_rule = refit_rule_end(
                                tail_ek_rule,
                                orig_rules.as_deref(),
                                &master_sched,
                                matches!(new_sched, EkSchedule::AllDay { .. }),
                                display_tz,
                            )?;
                        }

                        // Snapshot the expected RRULE string and an unattached copy BEFORE
                        // attaching `tail_ek_rule` to `target`: EventKit mutates an attached
                        // `EKRecurrenceRule`'s `recurrenceEnd` in place during a `FutureEvents`
                        // split (subtracting prior occurrences a second time).
                        let post_save_fixup = match &tail_ek_rule {
                            Some(ek_rule) => {
                                let expected_all_day =
                                    matches!(new_sched, EkSchedule::AllDay { .. });
                                let expected_str = unsaved_ek_rule_to_rrule_string(
                                    ek_rule,
                                    expected_all_day,
                                    display_tz,
                                );
                                let fresh_copy = clone_ek_rule_with(ek_rule, None, None)?;
                                Some((expected_str, fresh_copy))
                            }
                            None => None,
                        };

                        write_ek_schedule(&target, &new_sched, display_tz)?;
                        apply_ek_field_changes(&target, target_cal.as_deref(), &changes)?;
                        if let Some(ref ek_rule) = tail_ek_rule {
                            set_ek_recurrence_rule(&target, Some(ek_rule));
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
                        if let Some((expected_str, fresh_expected_rule)) = post_save_fixup {
                            let fresh = unsafe { EKEventStore::new() };
                            let ns_new_id = NSString::from_str(&new_series_id);
                            if let Some(new_master) =
                                unsafe { fresh.eventWithIdentifier(&ns_new_id) }
                            {
                                let actual_all_day = unsafe { new_master.isAllDay() };
                                let actual_str =
                                    unsafe { new_master.recurrenceRules() }.and_then(|rules| {
                                        rules.to_vec().into_iter().next().and_then(|r| {
                                            ek_rule_to_rrule_string(&r, actual_all_day)
                                        })
                                    });
                                if expected_str.is_some() && actual_str != expected_str {
                                    set_ek_recurrence_rule(&new_master, Some(&fresh_expected_rule));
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

                        if new_series_id != series_id
                            && target_occ_start > master_sched.start_timestamp(display_tz)?
                        {
                            truncate_split_original(series_id, target_occ_start, display_tz)?;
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

                        let orig_rules = unsafe { master.recurrenceRules() };
                        let mut new_rule_change = plan_all_ek_rule(
                            orig_rules.as_deref(),
                            &changes.recurrence,
                            wd_shift,
                            display_tz,
                        )?;
                        let was_all_day = matches!(master_sched, EkSchedule::AllDay { .. });
                        let is_all_day = matches!(new_master_sched, EkSchedule::AllDay { .. });
                        if changes.recurrence.is_none() && was_all_day != is_all_day {
                            new_rule_change = refit_rule_end(
                                new_rule_change.flatten(),
                                orig_rules.as_deref(),
                                &master_sched,
                                is_all_day,
                                display_tz,
                            )?
                            .map(Some);
                        }

                        write_ek_schedule(&master, &new_master_sched, display_tz)?;
                        apply_ek_field_changes(&master, target_cal.as_deref(), &changes)?;
                        if let Some(rule_opt) = new_rule_change {
                            set_ek_recurrence_rule(&master, rule_opt.as_deref());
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

    fn calendar_sources(&self) -> Result<Vec<SourceInfo>, StoreError> {
        Self::check_permission()?;
        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            Ok(source_infos(&unsafe { store.sources() }.to_vec()))
        })
    }

    fn create_calendar(&self, title: &str, source: Option<&str>) -> Result<Calendar, StoreError> {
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
            // Never default to the source of `defaultCalendarForNewEvents()`: on an iCloud
            // account that would sync every temporary calendar to the user's other devices.
            let mut ek_sources = unsafe { store.sources() }.to_vec();
            let infos = source_infos(&ek_sources);
            let source = ek_sources.swap_remove(pick_test_calendar_source(&infos, source)?);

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

    /// EventKit gives a new all-day event the calendar's default alert as soon as it becomes
    /// all-day. Explicit alarms must replace that default, not sit next to it. The events are
    /// built in memory and never saved; the test needs Calendar access and a writable calendar
    /// with a default all-day alert, and returns early otherwise.
    #[test]
    fn explicit_alarms_replace_the_calendar_default_on_new_all_day_events() {
        if EventKitStore::new().calendar_access() != "granted" {
            return;
        }
        autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let tz = TimeZone::system();
            let new_event = |cal: &EKCalendar, alarms: Vec<i64>| {
                let event = NewEvent {
                    calendar_id: String::new(),
                    title: "calctl default alarm probe".to_string(),
                    timing: NewEventTiming::AllDay {
                        start_date: jiff::civil::date(2030, 3, 1),
                        day_count: 1,
                    },
                    location: None,
                    notes: None,
                    url: None,
                    recurrence: None,
                    alarms,
                };
                let ev = build_new_ek_event(&store, cal, &event, &tz).expect("build event");
                let mut offsets: Vec<f64> = unsafe { ev.alarms() }
                    .map(|a| a.to_vec())
                    .unwrap_or_default()
                    .iter()
                    .map(|a| unsafe { a.relativeOffset() })
                    .collect();
                offsets.sort_by(f64::total_cmp);
                offsets
            };

            let calendars = unsafe { store.calendarsForEntityType(EKEntityType::Event) }.to_vec();
            let Some(cal) = calendars.iter().find(|cal| {
                (unsafe { cal.allowsContentModifications() }) && !new_event(cal, vec![]).is_empty()
            }) else {
                eprintln!("no writable calendar with a default all-day alert; skipping");
                return;
            };

            assert_eq!(new_event(cal, vec![900]), vec![-54_000.0]);
            assert_eq!(new_event(cal, vec![0, 60]), vec![-3_600.0, 0.0]);
        });
    }

    #[test]
    fn ek_rule_to_rrule_string_preserves_full_rrule_components() {
        autoreleasepool(|_| {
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
                ek_rule_to_rrule_string(&rule_1mo, false).as_deref(),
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
                ek_rule_to_rrule_string(&rule_thanksgiving, false).as_deref(),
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
                ek_rule_to_rrule_string(&rule_setpos, false).as_deref(),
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
                ek_rule_to_rrule_string(&rule_weekno, false).as_deref(),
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
                ek_rule_to_rrule_string(&rule_yearday, false).as_deref(),
                Some("FREQ=YEARLY;BYYEARDAY=1,-1")
            );
        });
    }

    #[test]
    fn plan_future_ek_rule_preserves_unmodified_complex_rules_and_refuses_lossy_edits() {
        autoreleasepool(|_| {
            let rome = TimeZone::get("Europe/Rome").unwrap();
            let master_start = rome
                .to_timestamp(jiff::civil::DateTime::constant(2030, 1, 7, 9, 0, 0, 0))
                .unwrap();
            let third_occ = rome
                .to_timestamp(jiff::civil::DateTime::constant(2030, 1, 21, 9, 0, 0, 0))
                .unwrap();
            let master_sched = EkSchedule::Timed {
                start: master_start,
                duration: SignedDuration::from_mins(15),
                tz: rome.clone(),
                has_explicit_tz: true,
            };

            // 1. Complex Calendar.app rule (BYDAY=1MO, no COUNT) with title-only edit:
            //    must return Ok(None) so EventKit splits natively without rewriting the rule.
            let first_mon =
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek_weekNumber(EKWeekday::Monday, 1) };
            let days_1mo = NSArray::from_retained_slice(&[first_mon]);
            let rule_1mo = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Monthly,
                    1,
                    Some(&days_1mo),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            };
            let rules_1mo = NSArray::from_retained_slice(&[rule_1mo]);
            let planned = plan_future_ek_rule(
                Some(&rules_1mo),
                &None,
                &master_sched,
                third_occ,
                None,
                &rome,
            )
            .expect("title-only future split on 1MO should succeed");
            assert!(
                planned.is_none(),
                "must not rewrite rule when neither COUNT, weekday, nor --repeat changed"
            );

            // 2. Complex rule (BYDAY=1MO) WITH weekday shift -> must refuse with InvalidInput.
            let err = plan_future_ek_rule(
                Some(&rules_1mo),
                &None,
                &master_sched,
                third_occ,
                Some((Weekday::Monday, Weekday::Tuesday)),
                &rome,
            )
            .expect_err("weekday shift on ordinal BYDAY must be refused");
            assert!(matches!(err, StoreError::InvalidInput(_)), "got {err:?}");

            // 3. Complex rule (BYDAY=1MO) WITH COUNT=10 -> must refuse with InvalidInput
            //    rather than corrupting the rule into BYDAY=MO.
            let end_10 = unsafe { EKRecurrenceEnd::recurrenceEndWithOccurrenceCount(10) };
            let rule_1mo_count = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Monthly,
                    1,
                    Some(&days_1mo),
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(&end_10),
                )
            };
            let rules_1mo_count = NSArray::from_retained_slice(&[rule_1mo_count]);
            let err = plan_future_ek_rule(
                Some(&rules_1mo_count),
                &None,
                &master_sched,
                third_occ,
                None,
                &rome,
            )
            .expect_err("COUNT split on unsupported rule must be refused");
            assert!(matches!(err, StoreError::InvalidInput(_)), "got {err:?}");

            // 4. Supported v1 rule with COUNT=10 split at 3rd occurrence -> COUNT=8.
            let v1 = RRule::parse("FREQ=WEEKLY;BYDAY=MO;COUNT=10").unwrap();
            let ek_v1 = rrule_to_ek_rule(&v1, &rome).unwrap();
            let rules_v1 = NSArray::from_retained_slice(&[ek_v1]);
            let tail = plan_future_ek_rule(
                Some(&rules_v1),
                &None,
                &master_sched,
                third_occ,
                None,
                &rome,
            )
            .expect("v1 COUNT split should succeed")
            .expect("COUNT adjustment must return a replacement rule");
            assert_eq!(
                ek_rule_to_rrule_string(&tail, false).as_deref(),
                Some("FREQ=WEEKLY;BYDAY=MO;COUNT=8")
            );

            // 5. Rule with extra component (BYMONTH=6) + plain BYDAY=MO + weekday shift
            //    -> preserves BYMONTH=6 while shifting MO -> TU.
            let plain_mon = unsafe { EKRecurrenceDayOfWeek::dayOfWeek(EKWeekday::Monday) };
            let days_mo = NSArray::from_retained_slice(&[plain_mon]);
            let june = NSArray::from_retained_slice(&[NSNumber::numberWithInteger(6)]);
            let rule_yearly_june = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Yearly,
                    1,
                    Some(&days_mo),
                    None,
                    Some(&june),
                    None,
                    None,
                    None,
                    None,
                )
            };
            let rules_june = NSArray::from_retained_slice(&[rule_yearly_june]);
            let shifted = plan_future_ek_rule(
                Some(&rules_june),
                &None,
                &master_sched,
                third_occ,
                Some((Weekday::Monday, Weekday::Tuesday)),
                &rome,
            )
            .expect("weekday shift on plain BYDAY with BYMONTH should succeed")
            .expect("weekday shift must return updated rule");
            assert_eq!(
                ek_rule_to_rrule_string(&shifted, false).as_deref(),
                Some("FREQ=YEARLY;BYDAY=TU;BYMONTH=6")
            );
        });
    }

    #[test]
    fn plan_all_ek_rule_preserves_components_and_refuses_ordinal_weekday_shift() {
        autoreleasepool(|_| {
            let rome = TimeZone::get("Europe/Rome").unwrap();

            // 1. BYDAY=1MO with no weekday shift -> untouched (Ok(None)).
            let first_mon =
                unsafe { EKRecurrenceDayOfWeek::dayOfWeek_weekNumber(EKWeekday::Monday, 1) };
            let days_1mo = NSArray::from_retained_slice(&[first_mon]);
            let rule_1mo = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Monthly,
                    1,
                    Some(&days_1mo),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
            };
            let rules_1mo = NSArray::from_retained_slice(&[rule_1mo]);
            assert!(
                plan_all_ek_rule(Some(&rules_1mo), &None, None, &rome)
                    .unwrap()
                    .is_none()
            );

            // 2. BYDAY=1MO with weekday shift -> refused with InvalidInput.
            let err = plan_all_ek_rule(
                Some(&rules_1mo),
                &None,
                Some((Weekday::Monday, Weekday::Tuesday)),
                &rome,
            )
            .expect_err("weekday shift on ordinal BYDAY must be refused");
            assert!(matches!(err, StoreError::InvalidInput(_)), "got {err:?}");

            // 3. BYDAY=MO;BYMONTH=6 with weekday shift -> preserves BYMONTH=6, shifts MO -> TU.
            let plain_mon = unsafe { EKRecurrenceDayOfWeek::dayOfWeek(EKWeekday::Monday) };
            let days_mo = NSArray::from_retained_slice(&[plain_mon]);
            let june = NSArray::from_retained_slice(&[NSNumber::numberWithInteger(6)]);
            let rule_june = unsafe {
                EKRecurrenceRule::initRecurrenceWithFrequency_interval_daysOfTheWeek_daysOfTheMonth_monthsOfTheYear_weeksOfTheYear_daysOfTheYear_setPositions_end(
                    EKRecurrenceRule::alloc(),
                    EKRecurrenceFrequency::Yearly,
                    1,
                    Some(&days_mo),
                    None,
                    Some(&june),
                    None,
                    None,
                    None,
                    None,
                )
            };
            let rules_june = NSArray::from_retained_slice(&[rule_june]);
            let updated = plan_all_ek_rule(
                Some(&rules_june),
                &None,
                Some((Weekday::Monday, Weekday::Tuesday)),
                &rome,
            )
            .expect("weekday shift on plain BYDAY with BYMONTH should succeed")
            .expect("rule update expected")
            .expect("replacement rule expected");
            assert_eq!(
                ek_rule_to_rrule_string(&updated, false).as_deref(),
                Some("FREQ=YEARLY;BYDAY=TU;BYMONTH=6")
            );

            // 4. Multi-day BYDAY=MO,WE,FR with weekday shift -> untouched (Ok(None)).
            let multi_v1 = RRule::parse("FREQ=WEEKLY;BYDAY=MO,WE,FR").unwrap();
            let ek_multi = rrule_to_ek_rule(&multi_v1, &rome).unwrap();
            let rules_multi = NSArray::from_retained_slice(&[ek_multi]);
            assert!(
                plan_all_ek_rule(
                    Some(&rules_multi),
                    &None,
                    Some((Weekday::Monday, Weekday::Tuesday)),
                    &rome,
                )
                .unwrap()
                .is_none()
            );

            // 5. Explicit --no-repeat on BYDAY=1MO -> Ok(Some(None)).
            let cleared = plan_all_ek_rule(Some(&rules_1mo), &Some(None), None, &rome).unwrap();
            assert!(matches!(cleared, Some(None)));

            // 6. Explicit --repeat on BYDAY=1MO -> replaces with requested rule.
            let replaced = plan_all_ek_rule(
                Some(&rules_1mo),
                &Some(Some("FREQ=DAILY".to_string())),
                None,
                &rome,
            )
            .unwrap()
            .expect("update expected")
            .expect("replacement rule expected");
            assert_eq!(
                ek_rule_to_rrule_string(&replaced, false).as_deref(),
                Some("FREQ=DAILY")
            );
        });
    }
}
