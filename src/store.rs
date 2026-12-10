use serde::Serialize;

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

pub trait CalendarStore: Send + Sync {
    fn calendars(&self) -> Vec<Calendar>;
}

pub struct InMemoryStore {
    calendars: Vec<Calendar>,
}

impl InMemoryStore {
    pub fn seeded() -> Self {
        Self {
            calendars: vec![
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
            ],
        }
    }
}

impl CalendarStore for InMemoryStore {
    fn calendars(&self) -> Vec<Calendar> {
        self.calendars.clone()
    }
}
