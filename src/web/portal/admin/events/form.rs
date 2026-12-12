//! The admin event form: the raw values a submission carried, and the
//! typed validation that turns them into service input.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    domain::{Event, EventType, EventVisibility, Recurrence, SeriesPassPricing, WeekdayCode},
    web::portal::admin::forms::{FormErrors, SubmittedForm, TypeOption},
};

use super::single::parse_price;

/// Every field of the create/update event form exactly as submitted.
/// The "new" page renders from this — defaults on a fresh page, the
/// admin's own input when a submission was not saved — so validation
/// failing on one field never discards the others.
///
/// Also what an incomplete draft stores, as JSON. Every field defaults
/// when absent, so a draft written by an older version of the form
/// still loads.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EventFormValues {
    pub title: String,
    pub description: String,
    pub event_type: String,
    pub visibility: String,
    pub start_time: String,
    pub end_time: String,
    pub location: String,
    pub max_attendees: String,
    pub rsvp_required: bool,
    pub member_price: String,
    pub guest_price: String,
    pub guest_registration_enabled: bool,
    pub repeat_kind: String,
    pub repeat_interval: String,
    pub repeat_weekdays: Vec<String>,
    pub repeat_day: String,
    pub repeat_weekday: String,
    pub repeat_ordinal: String,
    pub repeat_until: String,
    pub series_member_price: String,
    pub series_guest_price: String,
    pub series_capacity: String,
    pub series_guest_registration_enabled: bool,
}

/// The fields every event has, validated. Shared by create and update.
pub(super) struct EventFields {
    pub title: String,
    pub description: String,
    /// The legacy enum column, which the member-facing lists and the
    /// public API still read. Derived from the configured type.
    pub event_type: EventType,
    /// The configured type the admin chose. `None` only for an event
    /// saved before types were recorded, edited without choosing one.
    pub event_type_id: Option<Uuid>,
    pub visibility: EventVisibility,
    pub start_time: DateTime<Utc>,
    pub end_time: Option<DateTime<Utc>>,
    pub location: Option<String>,
    pub max_attendees: Option<i32>,
    pub rsvp_required: bool,
    pub member_price_cents: i64,
    pub guest_price_cents: i64,
    pub guest_registration_enabled: bool,
}

/// The recurrence part of the create form, validated. All-default for a
/// one-off event.
#[derive(Default)]
pub(super) struct SeriesFields {
    pub recurrence: Option<Recurrence>,
    pub until: Option<DateTime<Utc>>,
    pub pricing: SeriesPassPricing,
}

impl EventFormValues {
    /// What a fresh "new event" page shows.
    pub fn for_new() -> Self {
        Self {
            repeat_interval: "1".to_string(),
            ..Self::default()
        }
    }

    pub(super) fn from_submitted(form: &SubmittedForm) -> Self {
        let text = |name: &str| form.text(name).to_string();
        Self {
            title: text("title"),
            description: text("description"),
            event_type: text("event_type"),
            visibility: text("visibility"),
            start_time: text("start_time"),
            end_time: text("end_time"),
            location: text("location"),
            max_attendees: text("max_attendees"),
            rsvp_required: form.checked("rsvp_required"),
            member_price: text("member_price"),
            guest_price: text("guest_price"),
            guest_registration_enabled: form.checked("guest_registration_enabled"),
            repeat_kind: text("repeat_kind"),
            repeat_interval: text("repeat_interval"),
            repeat_weekdays: form.all("repeat_weekdays"),
            repeat_day: text("repeat_day"),
            repeat_weekday: text("repeat_weekday"),
            repeat_ordinal: text("repeat_ordinal"),
            repeat_until: text("repeat_until"),
            series_member_price: text("series_member_price"),
            series_guest_price: text("series_guest_price"),
            series_capacity: text("series_capacity"),
            series_guest_registration_enabled: form.checked("series_guest_registration_enabled"),
        }
    }

    pub fn has_weekday(&self, code: &str) -> bool {
        self.repeat_weekdays.iter().any(|day| day == code)
    }

    /// The submitted repeat kind, narrowed to the values the form offers.
    /// The page hands this to script, so it is never the raw string.
    pub fn recurrence_kind(&self) -> &'static str {
        match self.repeat_kind.as_str() {
            "weekly" => "weekly",
            "monthly_dom" => "monthly_dom",
            "monthly_weekday" => "monthly_weekday",
            _ => "none",
        }
    }

    /// The JSON an incomplete draft stores.
    pub(super) fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The values of a stored draft, or `None` when it cannot be read.
    pub(super) fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }

    /// `types` are the configured types the form offered. `existing` is
    /// the event being edited, `None` on create: an edit may leave in
    /// place a stored value that could not be newly entered, so that a
    /// rule added later never blocks every other change to an old event.
    pub(super) fn fields(
        &self,
        types: &[TypeOption],
        existing: Option<&Event>,
    ) -> Result<EventFields, Vec<String>> {
        let mut errors = FormErrors::default();

        errors.required("Title", &self.title);
        let start_time = match errors.required("Start time", &self.start_time) {
            Some(raw) => errors.datetime("Start time", raw),
            None => None,
        };
        let end_time = errors.datetime("End time", &self.end_time);
        let max_attendees = errors.number::<i32>("Max attendees", &self.max_attendees);
        let stored_max = existing.and_then(|event| event.max_attendees);
        if max_attendees.is_some_and(|max| max < 1) && max_attendees != stored_max {
            errors.push("Max attendees must be 1 or more");
        }
        // Guest registration at a zero price is a valid, supported
        // combination (the free workshop) — the flag and the price are
        // not cross-validated against each other on purpose.
        let member_price_cents = errors.labelled("Member price", parse_price(&self.member_price));
        let guest_price_cents = errors.labelled("Guest price", parse_price(&self.guest_price));

        let event_type = errors.stored_type(
            "Event type",
            &self.event_type,
            types,
            existing.map(|event| (event.event_type_id, &event.event_type)),
            legacy_event_type,
        );
        // The field is disabled on a session of a series, so the browser
        // submits nothing for it.
        let visibility = match (self.visibility.as_str(), existing) {
            ("", Some(event)) if event.series_id.is_some() => event.visibility.clone(),
            ("Public", _) => EventVisibility::Public,
            ("AdminOnly", _) => EventVisibility::AdminOnly,
            _ => EventVisibility::MembersOnly,
        };

        match (
            start_time,
            member_price_cents,
            guest_price_cents,
            event_type,
        ) {
            (
                Some(start_time),
                Some(member_price_cents),
                Some(guest_price_cents),
                Some((event_type, event_type_id)),
            ) if errors.is_empty() => Ok(EventFields {
                title: self.title.clone(),
                description: self.description.clone(),
                event_type,
                event_type_id,
                visibility,
                start_time,
                end_time,
                location: Some(self.location.clone()).filter(|l| !l.is_empty()),
                max_attendees,
                rsvp_required: self.rsvp_required,
                member_price_cents,
                guest_price_cents,
                guest_registration_enabled: self.guest_registration_enabled,
            }),
            _ => Err(errors.into_messages()),
        }
    }

    /// The recurrence rule and class-pass pricing, when the admin asked
    /// for a repeating event. Pass pricing is only read then — a one-off
    /// event has no series, and silently carrying a price into one would
    /// be a charge nobody could ever be enrolled against.
    ///
    /// The bounded-class rule (a priced class needs an "Until" date) is
    /// NOT checked here: it lives in the service, so a hand-posted form
    /// can't route around it.
    pub(super) fn series(&self) -> Result<SeriesFields, Vec<String>> {
        if matches!(self.repeat_kind.as_str(), "" | "none") {
            return Ok(SeriesFields::default());
        }
        let mut errors = FormErrors::default();

        let interval = errors.number::<u32>("Repeat interval", or_one(&self.repeat_interval));
        let ordinal = errors.number::<i32>("Repeat ordinal", or_one(&self.repeat_ordinal));
        let day = errors.number::<u32>("Day of month", &self.repeat_day);
        let recurrence = match (interval, ordinal) {
            (Some(interval), Some(ordinal)) => errors.labelled(
                "Invalid recurrence",
                build_recurrence(
                    &self.repeat_kind,
                    interval,
                    &self.repeat_weekdays,
                    day,
                    &self.repeat_weekday,
                    ordinal,
                ),
            ),
            _ => None,
        };
        let until = errors.datetime("Repeat until", &self.repeat_until);

        let member_price_cents =
            errors.labelled("Member pass price", parse_price(&self.series_member_price));
        let guest_price_cents =
            errors.labelled("Guest pass price", parse_price(&self.series_guest_price));
        // Zero or below means "no limit", which is what an operator
        // clearing the field intends — not "nobody may enroll".
        let max_enrollments = errors
            .number::<i32>("Class capacity", &self.series_capacity)
            .filter(|capacity| *capacity > 0);

        match (recurrence, member_price_cents, guest_price_cents) {
            (Some(recurrence), Some(member_price_cents), Some(guest_price_cents))
                if errors.is_empty() =>
            {
                Ok(SeriesFields {
                    recurrence: Some(recurrence),
                    until,
                    pricing: SeriesPassPricing {
                        member_price_cents,
                        guest_price_cents,
                        guest_registration_enabled: self.series_guest_registration_enabled,
                        max_enrollments,
                    },
                })
            }
            _ => Err(errors.into_messages()),
        }
    }
}

/// The closest value of the legacy `events.event_type` column for a
/// configured type's slug.
fn legacy_event_type(slug: &str) -> EventType {
    match slug {
        "workshop" => EventType::Workshop,
        "ctf" => EventType::CTF,
        "social" => EventType::Social,
        "training" => EventType::Training,
        "hackathon" => EventType::Hackathon,
        _ => EventType::Meeting,
    }
}

/// A blank interval or ordinal means the form's own default of 1.
fn or_one(raw: &str) -> &str {
    if raw.trim().is_empty() {
        "1"
    } else {
        raw
    }
}

fn build_recurrence(
    kind: &str,
    interval: u32,
    weekdays: &[String],
    day: Option<u32>,
    weekday: &str,
    ordinal: i32,
) -> Result<Recurrence, &'static str> {
    fn parse_wd(s: &str) -> Result<WeekdayCode, &'static str> {
        match s {
            "mon" => Ok(WeekdayCode::Mon),
            "tue" => Ok(WeekdayCode::Tue),
            "wed" => Ok(WeekdayCode::Wed),
            "thu" => Ok(WeekdayCode::Thu),
            "fri" => Ok(WeekdayCode::Fri),
            "sat" => Ok(WeekdayCode::Sat),
            "sun" => Ok(WeekdayCode::Sun),
            _ => Err("invalid weekday"),
        }
    }

    let rule = match kind {
        "weekly" => Recurrence::WeeklyByDay {
            interval,
            weekdays: weekdays
                .iter()
                .map(|s| parse_wd(s))
                .collect::<Result<Vec<_>, _>>()?,
        },
        "monthly_dom" => Recurrence::MonthlyByDayOfMonth {
            interval,
            day: day.ok_or("day-of-month is required")?,
        },
        "monthly_weekday" => Recurrence::MonthlyByWeekdayOrdinal {
            interval,
            weekday: parse_wd(weekday)?,
            ordinal,
        },
        _ => return Err("unknown recurrence kind"),
    };
    rule.validate()?;
    Ok(rule)
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::EventFormValues;
    use crate::{
        domain::{EventType, EventVisibility, Recurrence},
        web::portal::admin::forms::TypeOption,
    };

    fn types() -> Vec<TypeOption> {
        [
            ("Member Meeting", "member-meeting"),
            ("Workshop", "workshop"),
        ]
        .into_iter()
        .map(|(name, slug)| TypeOption {
            id: Uuid::new_v4(),
            name: name.to_string(),
            slug: slug.to_string(),
        })
        .collect()
    }

    /// Valid but for the type, which only a caller holding the
    /// configured types can fill in.
    fn valid() -> EventFormValues {
        EventFormValues {
            title: "Spring Social".to_string(),
            start_time: "2099-06-01T18:30".to_string(),
            ..EventFormValues::for_new()
        }
    }

    fn of_type(option: &TypeOption) -> EventFormValues {
        EventFormValues {
            event_type: option.id.to_string(),
            ..valid()
        }
    }

    #[test]
    fn a_minimal_form_is_a_free_members_only_one_off() {
        let types = types();
        let form = of_type(&types[0]);
        let fields = form.fields(&types, None).expect("valid");
        assert_eq!(fields.title, "Spring Social");
        assert_eq!(fields.visibility, EventVisibility::MembersOnly);
        assert_eq!(fields.member_price_cents, 0);
        assert!(fields.end_time.is_none() && fields.location.is_none());
        assert!(form.series().expect("valid").recurrence.is_none());
    }

    #[test]
    fn every_invalid_field_is_reported_at_once() {
        let form = EventFormValues {
            title: "   ".to_string(),
            start_time: String::new(),
            end_time: "soon".to_string(),
            max_attendees: "0".to_string(),
            member_price: "-5".to_string(),
            guest_price: "free".to_string(),
            ..EventFormValues::for_new()
        };
        assert_eq!(
            form.fields(&types(), None).err().expect("invalid"),
            [
                "Title is required",
                "Start time is required",
                "End time is not a valid date and time",
                "Max attendees must be 1 or more",
                "Member price: Price can't be negative",
                "Guest price: Invalid price",
                "Event type is required",
            ],
        );
    }

    #[test]
    fn the_chosen_type_is_kept_by_id_with_its_nearest_legacy_value() {
        let types = types();
        let workshop = of_type(&types[1]).fields(&types, None).expect("valid");
        assert_eq!(workshop.event_type_id, Some(types[1].id));
        assert!(matches!(workshop.event_type, EventType::Workshop));

        // A type the legacy column has no word for is still the type.
        let meeting = of_type(&types[0]).fields(&types, None).expect("valid");
        assert_eq!(meeting.event_type_id, Some(types[0].id));
        assert!(matches!(meeting.event_type, EventType::Meeting));
    }

    #[test]
    fn a_type_that_is_not_configured_is_an_error_not_a_default() {
        let types = types();
        for submitted in ["Workshop", "workshop", &Uuid::new_v4().to_string()] {
            let form = EventFormValues {
                event_type: submitted.to_string(),
                ..valid()
            };
            assert_eq!(
                form.fields(&types, None).err().expect("invalid"),
                ["Event type is not one of the configured types"],
                "{submitted}",
            );
        }
    }

    #[test]
    fn a_draft_round_trips_and_tolerates_missing_fields() {
        let form = EventFormValues {
            title: "<b>Spring</b> \"Social\"".to_string(),
            repeat_weekdays: vec!["tue".to_string(), "thu".to_string()],
            rsvp_required: true,
            ..valid()
        };
        let restored = EventFormValues::from_json(&form.to_json()).expect("readable");
        assert_eq!(restored.title, form.title);
        assert_eq!(restored.start_time, form.start_time);
        assert_eq!(restored.repeat_weekdays, form.repeat_weekdays);
        assert!(restored.rsvp_required);

        let sparse = EventFormValues::from_json(r#"{"title":"Only this","added_later":1}"#)
            .expect("readable");
        assert_eq!(sparse.title, "Only this");
        assert!(sparse.start_time.is_empty() && !sparse.rsvp_required);

        for unreadable in ["", "not json", r#"{"title":7}"#] {
            assert!(
                EventFormValues::from_json(unreadable).is_none(),
                "{unreadable:?}"
            );
        }
    }

    #[test]
    fn recurrence_fields_are_ignored_for_a_one_off() {
        let form = EventFormValues {
            repeat_interval: "often".to_string(),
            series_member_price: "-1".to_string(),
            ..valid()
        };
        assert!(form.series().expect("ignored").recurrence.is_none());
    }

    #[test]
    fn a_weekly_series_carries_its_rule_and_pass_pricing() {
        let form = EventFormValues {
            repeat_kind: "weekly".to_string(),
            repeat_interval: String::new(),
            repeat_weekdays: vec!["tue".to_string()],
            repeat_until: "2099-09-01T00:00".to_string(),
            series_member_price: "40".to_string(),
            series_capacity: "0".to_string(),
            ..valid()
        };
        let series = form.series().expect("valid");
        assert!(matches!(
            series.recurrence,
            Some(Recurrence::WeeklyByDay { interval: 1, .. })
        ));
        assert!(series.until.is_some());
        assert_eq!(series.pricing.member_price_cents, 4000);
        assert_eq!(series.pricing.max_enrollments, None);
    }

    #[test]
    fn a_broken_series_reports_rule_date_and_price_together() {
        let form = EventFormValues {
            repeat_kind: "monthly_dom".to_string(),
            repeat_until: "never".to_string(),
            series_guest_price: "-1".to_string(),
            ..valid()
        };
        assert_eq!(
            form.series().err().expect("invalid"),
            [
                "Invalid recurrence: day-of-month is required",
                "Repeat until is not a valid date and time",
                "Guest pass price: Price can't be negative",
            ],
        );
    }

    #[test]
    fn an_unknown_repeat_kind_is_rejected_not_treated_as_one_off() {
        let form = EventFormValues {
            repeat_kind: "fortnightly".to_string(),
            ..valid()
        };
        assert_eq!(
            form.series().err().expect("invalid"),
            ["Invalid recurrence: unknown recurrence kind"],
        );
        assert_eq!(form.recurrence_kind(), "none");
    }
}
