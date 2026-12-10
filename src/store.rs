use std::sync::Mutex;

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Span, Timestamp};
use serde::{Deserialize, Serialize};

use crate::dates::{date_midnight_in_tz, process_timezone, today_in};
use crate::rrule::RRule;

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

#[derive(Debug, Clone)]
pub enum StoreError {
    NotFound(String),
    InvalidInput(String),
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

pub trait CalendarStore: Send + Sync {
    fn calendars(&self) -> Vec<Calendar>;

    fn occurrences_in_range(
        &self,
        from: Timestamp,
        to: Timestamp,
        calendar_ids: Option<&[String]>,
        display_tz: &TimeZone,
    ) -> Vec<EventOccurrence>;

    fn get_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        display_tz: &TimeZone,
    ) -> Option<EventOccurrence>;

    fn create_event(
        &self,
        event: NewEvent,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError>;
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
        match &self.schedule {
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
}

struct StoreState {
    events: Vec<StoredEvent>,
    next_id: u64,
}

pub struct InMemoryStore {
    calendars: Vec<Calendar>,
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
            },
        ];

        Self {
            calendars,
            state: Mutex::new(StoreState { events, next_id: 1 }),
        }
    }

    fn calendar_title(&self, calendar_id: &str) -> String {
        self.calendars
            .iter()
            .find(|c| c.id == calendar_id)
            .map(|c| c.title.clone())
            .unwrap_or_default()
    }

    fn calendar_by_id(&self, calendar_id: &str) -> Option<&Calendar> {
        self.calendars.iter().find(|c| c.id == calendar_id)
    }
}

impl CalendarStore for InMemoryStore {
    fn calendars(&self) -> Vec<Calendar> {
        self.calendars.clone()
    }

    fn occurrences_in_range(
        &self,
        from: Timestamp,
        to: Timestamp,
        calendar_ids: Option<&[String]>,
        display_tz: &TimeZone,
    ) -> Vec<EventOccurrence> {
        let state = self.state.lock().expect("in-memory store mutex poisoned");
        let mut out = Vec::new();

        for ev in &state.events {
            if let Some(allowed) = calendar_ids
                && !allowed.iter().any(|id| id == &ev.calendar_id)
            {
                continue;
            }

            let cal_title = self.calendar_title(&ev.calendar_id);

            if let Some(rule) = &ev.rrule {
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
                    out.push(ev.materialize(cal_title.clone(), start, end, Some(start)));
                }
            } else if let Some((start, end)) = ev.single_bounds(display_tz)
                && start < to
                && end > from
            {
                out.push(ev.materialize(cal_title, start, end, None));
            }
        }

        out
    }

    fn get_event(
        &self,
        series_id: &str,
        occurrence_start: Option<Timestamp>,
        display_tz: &TimeZone,
    ) -> Option<EventOccurrence> {
        let state = self.state.lock().expect("in-memory store mutex poisoned");
        let ev = state.events.iter().find(|e| e.id == series_id)?;
        let cal_title = self.calendar_title(&ev.calendar_id);

        if let Some(rule) = &ev.rrule {
            let pair = match (&ev.schedule, occurrence_start) {
                (
                    EventSchedule::Timed {
                        dtstart,
                        duration,
                        tz,
                        ..
                    },
                    Some(target),
                ) => rule.find_timed_occurrence(*dtstart, tz, *duration, target),
                (
                    EventSchedule::Timed {
                        dtstart,
                        duration,
                        tz,
                        ..
                    },
                    None,
                ) => rule.first_timed(*dtstart, tz, *duration),
                (
                    EventSchedule::AllDay {
                        start_date,
                        day_count,
                    },
                    Some(target),
                ) => rule.find_all_day_occurrence(*start_date, *day_count, display_tz, target),
                (
                    EventSchedule::AllDay {
                        start_date,
                        day_count,
                    },
                    None,
                ) => rule.first_all_day(*start_date, *day_count, display_tz),
            };
            let (start, end) = pair?;
            Some(ev.materialize(cal_title, start, end, Some(start)))
        } else {
            if occurrence_start.is_some() {
                return None;
            }
            let (start, end) = ev.single_bounds(display_tz)?;
            Some(ev.materialize(cal_title, start, end, None))
        }
    }

    fn create_event(
        &self,
        event: NewEvent,
        display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError> {
        let cal = self.calendar_by_id(&event.calendar_id).ok_or_else(|| {
            StoreError::NotFound(format!("calendar not found: {}", event.calendar_id))
        })?;
        if !cal.writable {
            return Err(StoreError::InvalidInput(format!(
                "calendar `{}` is read-only",
                cal.title
            )));
        }

        let rrule = match &event.recurrence {
            Some(raw) => Some(RRule::parse(raw).map_err(StoreError::InvalidInput)?),
            None => None,
        };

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

        let mut state = self.state.lock().expect("in-memory store mutex poisoned");
        let id = format!("mem-{}", state.next_id);

        let stored = StoredEvent {
            id,
            calendar_id: cal.id.clone(),
            title: event.title,
            schedule,
            location: event.location,
            notes: event.notes,
            url: event.url,
            recurrence: event.recurrence,
            rrule,
            alarms: event.alarms,
            attendees: vec![],
            organizer: None,
            availability: Availability::Busy,
        };

        let occ = if let Some(rule) = &stored.rrule {
            let pair = match &stored.schedule {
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
            };
            let (start, end) = pair.ok_or_else(|| {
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
}
