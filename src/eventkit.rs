use block2::RcBlock;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::Bool;
use objc2_core_graphics::{CGColor, CGColorRenderingIntent, CGColorSpace, kCGColorSpaceSRGB};
use objc2_event_kit::{EKAuthorizationStatus, EKEntityType, EKEventStore, EKSourceType};
use objc2_foundation::NSError;

use crate::protocol::ErrorBody;
use crate::store::{
    Calendar, CalendarStore, EventChanges, EventOccurrence, NewEvent, StoreError, WriteSpan,
};

pub struct EventKitStore;

impl EventKitStore {
    pub fn new() -> Self {
        Self
    }

    fn auth_status() -> EKAuthorizationStatus {
        unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) }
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
            return Err(ErrorBody::new(
                "permission_denied",
                "Calendar full access is not granted. Run `calctl daemon install` and click Allow on the Mac's screen, or enable calctl in System Settings > Privacy & Security > Calendars.",
            ));
        }

        let calendars = autoreleasepool(|_| {
            let store = unsafe { EKEventStore::new() };
            let default_id = unsafe { store.defaultCalendarForNewEvents() }
                .map(|c| unsafe { c.calendarIdentifier() }.to_string());
            let ek_calendars = unsafe { store.calendarsForEntityType(EKEntityType::Event) };

            let mut out = Vec::with_capacity(ek_calendars.count());
            for cal in ek_calendars.to_vec() {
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
                let default = default_id.as_deref() == Some(id.as_str());

                out.push(Calendar {
                    id,
                    title,
                    source,
                    source_type,
                    color,
                    writable,
                    default,
                });
            }
            out
        });

        Ok(calendars)
    }

    fn occurrences_in_range(
        &self,
        _from: Timestamp,
        _to: Timestamp,
        _calendar_ids: Option<&[String]>,
        _display_tz: &TimeZone,
    ) -> Result<Vec<EventOccurrence>, StoreError> {
        Err(StoreError::Calendar(
            "events is not implemented on EventKit yet".into(),
        ))
    }

    fn get_event(
        &self,
        _series_id: &str,
        _occurrence_start: Option<Timestamp>,
        _display_tz: &TimeZone,
    ) -> Result<Option<EventOccurrence>, StoreError> {
        Err(StoreError::Calendar(
            "get is not implemented on EventKit yet".into(),
        ))
    }

    fn create_event(
        &self,
        _event: NewEvent,
        _display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError> {
        Err(StoreError::Calendar(
            "add is not implemented on EventKit yet".into(),
        ))
    }

    fn update_event(
        &self,
        _series_id: &str,
        _occurrence_start: Option<Timestamp>,
        _changes: EventChanges,
        _span: WriteSpan,
        _display_tz: &TimeZone,
    ) -> Result<EventOccurrence, StoreError> {
        Err(StoreError::Calendar(
            "update is not implemented on EventKit yet".into(),
        ))
    }

    fn delete_event(
        &self,
        _series_id: &str,
        _occurrence_start: Option<Timestamp>,
        _span: WriteSpan,
        _display_tz: &TimeZone,
    ) -> Result<(), StoreError> {
        Err(StoreError::Calendar(
            "delete is not implemented on EventKit yet".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_to_hex_formats_uppercase_and_clamps() {
        assert_eq!(rgb_to_hex(0.0, 0.47843137, 1.0), "#007AFF");
        assert_eq!(rgb_to_hex(-0.2, 0.5, 1.5), "#0080FF");
        assert_eq!(rgb_to_hex(0.0, 0.0, 0.0), "#000000");
        assert_eq!(rgb_to_hex(1.0, 1.0, 1.0), "#FFFFFF");
    }
}
