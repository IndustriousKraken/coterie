//! The admin event form: the raw values a submission carried, and the
//! typed validation that turns them into service input.

use chrono::{DateTime, Utc};

use crate::{
    domain::{EventType, EventVisibility, Recurrence, SeriesPassPricing, WeekdayCode},
    web::portal::admin::forms::{FormErrors, SubmittedForm},
};

use super::single::parse_price;

/// Every field of the create/update event form exactly as submitted.
/// The "new" page renders from this — defaults on a fresh page, the
/// admin's own input when a submission was not saved — so validation
/// failing on one field never discards the others.
#[derive(Default)]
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
    pub event_type: EventType,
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

    pub(super) fn fields(&self) -> Result<EventFields, Vec<String>> {
        let mut errors = FormErrors::default();

        errors.required("Title", &self.title);
        let start_time = match errors.required("Start time", &self.start_time) {
            Some(raw) => errors.datetime("Start time", raw),
            None => None,
        };
        let end_time = errors.datetime("End time", &self.end_time);
        let max_attendees = errors.number::<i32>("Max attendees", &self.max_attendees);
        if max_attendees.is_some_and(|max| max < 1) {
            errors.push("Max attendees must be 1 or more");
        }
        // Guest registration at a zero price is a valid, supported
        // combination (the free workshop) — the flag and the price are
        // not cross-validated against each other on purpose.
        let member_price_cents = errors.labelled("Member price", parse_price(&self.member_price));
        let guest_price_cents = errors.labelled("Guest price", parse_price(&self.guest_price));

        let event_type = match self.event_type.as_str() {
            "Workshop" => EventType::Workshop,
            "CTF" => EventType::CTF,
            "Social" => EventType::Social,
            "Training" => EventType::Training,
            _ => EventType::Meeting,
        };
        let visibility = match self.visibility.as_str() {
            "Public" => EventVisibility::Public,
            "AdminOnly" => EventVisibility::AdminOnly,
            _ => EventVisibility::MembersOnly,
        };

        match (start_time, member_price_cents, guest_price_cents) {
            (Some(start_time), Some(member_price_cents), Some(guest_price_cents))
                if errors.is_empty() =>
            {
                Ok(EventFields {
                    title: self.title.clone(),
                    description: self.description.clone(),
                    event_type,
                    visibility,
                    start_time,
                    end_time,
                    location: Some(self.location.clone()).filter(|l| !l.is_empty()),
                    max_attendees,
                    rsvp_required: self.rsvp_required,
                    member_price_cents,
                    guest_price_cents,
                    guest_registration_enabled: self.guest_registration_enabled,
                })
            }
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
    use super::EventFormValues;
    use crate::domain::{EventVisibility, Recurrence};

    fn valid() -> EventFormValues {
        EventFormValues {
            title: "Spring Social".to_string(),
            start_time: "2099-06-01T18:30".to_string(),
            ..EventFormValues::for_new()
        }
    }

    #[test]
    fn a_minimal_form_is_a_free_members_only_one_off() {
        let form = valid();
        let fields = form.fields().expect("valid");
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
            form.fields().err().expect("invalid"),
            [
                "Title is required",
                "Start time is required",
                "End time is not a valid date and time",
                "Max attendees must be 1 or more",
                "Member price: Price can't be negative",
                "Guest price: Invalid price",
            ],
        );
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
