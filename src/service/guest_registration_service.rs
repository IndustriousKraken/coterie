//! Guest registration by email confirmation, for events and for classes.
//!
//! `POST /public/events/:id/register` and `POST /public/series/:id/enroll`
//! take a name and an email address from anyone. Acting on that at once
//! let a caller hold seats under addresses they do not own, and learn
//! from the answer whether a given address was already registered or had
//! paid. So a request now only does two things: it stores a
//! [`PendingRegistration`] and mails the address a link. The answer is
//! the same whatever the state of the address.
//!
//! The seat is claimed when the link's page is confirmed, through the
//! services that always claimed it ([`EventRegistrationService::register_guest`],
//! [`SeriesEnrollmentService::enroll_guest`]) — capacity, double-charge
//! and pricing rules live there and are not repeated here. Only that
//! step, reached with the emailed token, says anything about an existing
//! registration.
//!
//! The token is single-use, stored hashed, and expires after
//! [`CONFIRMATION_TTL_MINUTES`]. Confirmation mail is capped per address
//! ([`CONFIRMATIONS_PER_ADDRESS`] per [`CONFIRMATION_CAP_WINDOW_MINUTES`]),
//! on top of the per-IP limit the endpoints already apply.

use std::sync::Arc;

use chrono::{Duration, Utc};

use crate::{
    auth::tokens::{generate_token, hash_token},
    domain::{Event, EventSeries, PendingRegistration, RegistrationTarget},
    email::{
        self,
        templates::{RegistrationConfirmHtml, RegistrationConfirmText},
        EmailSender,
    },
    error::{AppError, Result},
    integrations::IntegrationManager,
    repository::{
        EventRepository, EventSeriesRepository, NewPendingRegistration,
        PendingRegistrationRepository,
    },
    service::{
        event_registration_service::{
            guest_attendee, EventRegistrationService, RegistrationOutcome,
        },
        series_enrollment_service::{
            load_enrollable, sessions_remaining, title_of, SeriesEnrollmentService,
        },
        settings_service::SettingsService,
    },
};

/// How long a confirmation link works.
pub const CONFIRMATION_TTL_MINUTES: i64 = 60;

/// Confirmation emails one address is sent per
/// [`CONFIRMATION_CAP_WINDOW_MINUTES`], across every event and class.
/// Enough for a household registering for several things in one sitting;
/// few enough that the endpoint is no use for filling an inbox.
pub const CONFIRMATIONS_PER_ADDRESS: i64 = 5;
pub const CONFIRMATION_CAP_WINDOW_MINUTES: i64 = 60;

/// How long an expired row is kept before [`GuestRegistrationService::prune_expired`]
/// removes it. Longer than the cap window, so the cap never undercounts.
const EXPIRED_RETENTION_HOURS: i64 = 24;

/// What a pending registration is for, loaded and still open to guests.
pub enum RegistrationSubject {
    Event(Event),
    Class {
        series: EventSeries,
        /// The sessions a guest may see, in order; never empty. The
        /// class is described to the guest from these alone — see
        /// [`load_enrollable`].
        occurrences: Vec<Event>,
    },
}

impl RegistrationSubject {
    pub fn title(&self) -> &str {
        match self {
            Self::Event(event) => &event.title,
            Self::Class { occurrences, .. } => title_of(occurrences),
        }
    }

    /// When it happens, as the registration pages phrase it: the start
    /// of an event, or how many sessions of a class remain and when the
    /// next one is. Wall-clock in the event's own zone.
    pub fn when(&self) -> String {
        match self {
            Self::Event(event) => event_when(event),
            Self::Class { occurrences, .. } => {
                let upcoming = sessions_remaining(occurrences);
                match upcoming.first() {
                    Some(first) => format!(
                        "{} session{} remaining, starting {}",
                        upcoming.len(),
                        if upcoming.len() == 1 { "" } else { "s" },
                        event_when(first),
                    ),
                    None => "This class has finished — no sessions remain.".to_string(),
                }
            }
        }
    }

    pub fn location(&self) -> Option<&str> {
        match self {
            Self::Event(event) => event.location.as_deref(),
            Self::Class { occurrences, .. } => {
                occurrences.first().and_then(|e| e.location.as_deref())
            }
        }
    }

    pub fn guest_price_cents(&self) -> i64 {
        match self {
            Self::Event(event) => event.guest_price_cents,
            Self::Class { series, .. } => series.guest_price_cents,
        }
    }

    /// Path of the page a guest registers from.
    pub fn register_path(&self) -> String {
        match self {
            Self::Event(event) => format!("/events/{}/register", event.id),
            Self::Class { series, .. } => format!("/classes/{}/register", series.id),
        }
    }
}

fn event_when(event: &Event) -> String {
    format!(
        "{} {}",
        event.start_time.format("%A, %B %-d, %Y at %-I:%M %p"),
        event.zone_abbr(),
    )
}

pub struct GuestRegistrationService {
    pending_repo: Arc<dyn PendingRegistrationRepository>,
    event_repo: Arc<dyn EventRepository>,
    series_repo: Arc<dyn EventSeriesRepository>,
    registration_service: Arc<EventRegistrationService>,
    enrollment_service: Arc<SeriesEnrollmentService>,
    email_sender: Arc<dyn EmailSender>,
    settings_service: Arc<SettingsService>,
    integration_manager: Arc<IntegrationManager>,
    base_url: String,
}

impl GuestRegistrationService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pending_repo: Arc<dyn PendingRegistrationRepository>,
        event_repo: Arc<dyn EventRepository>,
        series_repo: Arc<dyn EventSeriesRepository>,
        registration_service: Arc<EventRegistrationService>,
        enrollment_service: Arc<SeriesEnrollmentService>,
        email_sender: Arc<dyn EmailSender>,
        settings_service: Arc<SettingsService>,
        integration_manager: Arc<IntegrationManager>,
        base_url: String,
    ) -> Self {
        Self {
            pending_repo,
            event_repo,
            series_repo,
            registration_service,
            enrollment_service,
            email_sender,
            settings_service,
            integration_manager,
            base_url,
        }
    }

    /// Ask for a guest registration: store it pending and mail `email`
    /// a confirmation link. Claims nothing.
    ///
    /// `Ok(())` says only that the request was well-formed and the door
    /// is open. It is returned alike for an address that is new, already
    /// registered, already paid, or over its mail cap (in which case
    /// nothing is stored or sent) — the caller must tell the visitor to
    /// check their email and nothing more.
    ///
    /// Errors are the ones that hold for every address: a malformed name
    /// or email, or a subject that cannot take a guest registration at
    /// all. The caller has already established that `subject` is public
    /// and open to guests.
    pub async fn request(
        &self,
        subject: &RegistrationSubject,
        name: &str,
        email: &str,
    ) -> Result<()> {
        let guest = guest_attendee(name, email)?;
        let (Some(guest_name), Some(guest_email)) = (guest.guest_name(), guest.guest_email())
        else {
            return Err(AppError::Internal("guest identity without a name".into()));
        };

        let target = match subject {
            RegistrationSubject::Event(event) => {
                self.registration_service.check_guest_door(event).await?;
                RegistrationTarget::Event(event.id)
            }
            RegistrationSubject::Class { series, .. } => {
                self.enrollment_service.check_guest_door(series).await?;
                RegistrationTarget::Class(series.id)
            }
        };

        let token = generate_token();
        let now = Utc::now();
        let stored = self
            .pending_repo
            .create_within_cap(
                NewPendingRegistration {
                    token_hash: hash_token(&token),
                    target,
                    guest_name: guest_name.to_string(),
                    guest_email: guest_email.to_string(),
                    expires_at: now + Duration::minutes(CONFIRMATION_TTL_MINUTES),
                },
                CONFIRMATIONS_PER_ADDRESS,
                now - Duration::minutes(CONFIRMATION_CAP_WINDOW_MINUTES),
            )
            .await?;
        if !stored {
            tracing::warn!(
                "Guest registration confirmation withheld: an address reached its cap of {} \
                 per {} minutes",
                CONFIRMATIONS_PER_ADDRESS,
                CONFIRMATION_CAP_WINDOW_MINUTES,
            );
            return Ok(());
        }

        // Queued, not sent inline: the request must take the same time
        // whether or not a message goes out, and must not wait on SMTP.
        let message = ConfirmationMail {
            to: guest_email.to_string(),
            title: subject.title().to_string(),
            when: subject.when(),
            confirm_url: format!(
                "{}/register/confirm?token={}",
                self.base_url.trim_end_matches('/'),
                token,
            ),
        };
        let settings_service = self.settings_service.clone();
        let email_sender = self.email_sender.clone();
        self.integration_manager.run_in_background(
            "guest registration confirmation email",
            async move {
                if let Err(e) = message.send(&settings_service, email_sender.as_ref()).await {
                    tracing::error!("Guest registration confirmation email failed: {}", e);
                }
            },
        );
        Ok(())
    }

    /// The pending registration `token` opens and what it is for, or
    /// `None` when the link is unknown, used, expired, or its event or
    /// class is no longer open to guests. Read-only.
    pub async fn find(
        &self,
        token: &str,
    ) -> Result<Option<(PendingRegistration, RegistrationSubject)>> {
        let Some(pending) = self.pending_repo.find_live(&hash_token(token)).await? else {
            return Ok(None);
        };
        Ok(self
            .subject_of(&pending)
            .await?
            .map(|subject| (pending, subject)))
    }

    /// Confirm the registration `token` opens: use the token up and claim
    /// the seat or place through the existing service path.
    ///
    /// `Ok(None)` when the link is unknown, used or expired. Otherwise
    /// the outcome of the claim, which is the first point at which an
    /// existing registration for the address shows — to the holder of a
    /// token mailed to that address, and to nobody else.
    ///
    /// When the claim is refused or fails (full, payments unavailable)
    /// the error is returned and the token is put back, so the same link
    /// can be tried again until it expires.
    pub async fn confirm(&self, token: &str) -> Result<Option<RegistrationOutcome>> {
        let Some(pending) = self.pending_repo.consume(&hash_token(token)).await? else {
            return Ok(None);
        };
        let outcome = self.claim(&pending).await;
        if outcome.is_err() {
            if let Err(e) = self.pending_repo.release(pending.id).await {
                tracing::error!(
                    "Could not put back pending registration {} after a failed claim: {}",
                    pending.id,
                    e
                );
            }
        }
        outcome.map(Some)
    }

    /// Delete pending registrations that expired more than
    /// [`EXPIRED_RETENTION_HOURS`] ago. Returns the number removed. Run
    /// from the hourly maintenance task.
    pub async fn prune_expired(&self) -> Result<u64> {
        self.pending_repo
            .delete_expired_before(Utc::now() - Duration::hours(EXPIRED_RETENTION_HOURS))
            .await
    }

    async fn subject_of(
        &self,
        pending: &PendingRegistration,
    ) -> Result<Option<RegistrationSubject>> {
        Ok(match pending.target {
            RegistrationTarget::Event(event_id) => self
                .event_repo
                .find_by_id(event_id)
                .await?
                .filter(Event::publicly_registerable)
                .map(RegistrationSubject::Event),
            RegistrationTarget::Class(series_id) => {
                load_enrollable(&*self.event_repo, &*self.series_repo, series_id)
                    .await
                    .map(|(series, occurrences)| RegistrationSubject::Class {
                        series,
                        occurrences,
                    })
            }
        })
    }

    async fn claim(&self, pending: &PendingRegistration) -> Result<RegistrationOutcome> {
        let subject = self.subject_of(pending).await?.ok_or_else(|| {
            AppError::BadRequest("This is no longer open for registration.".to_string())
        })?;
        match &subject {
            RegistrationSubject::Event(event) => {
                self.registration_service
                    .register_guest(event, &pending.guest_name, &pending.guest_email)
                    .await
            }
            RegistrationSubject::Class { series, .. } => {
                self.enrollment_service
                    .enroll_guest(
                        series,
                        subject.title(),
                        &pending.guest_name,
                        &pending.guest_email,
                    )
                    .await
            }
        }
    }
}

struct ConfirmationMail {
    to: String,
    title: String,
    when: String,
    confirm_url: String,
}

impl ConfirmationMail {
    async fn send(
        &self,
        settings_service: &SettingsService,
        email_sender: &dyn EmailSender,
    ) -> Result<()> {
        let org_name = settings_service
            .get_value("org.name")
            .await
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Coterie".to_string());
        let html = RegistrationConfirmHtml {
            org_name: &org_name,
            event_title: &self.title,
            event_when: &self.when,
            confirm_url: &self.confirm_url,
            expires_minutes: CONFIRMATION_TTL_MINUTES,
        };
        let text = RegistrationConfirmText {
            org_name: &org_name,
            event_title: &self.title,
            event_when: &self.when,
            confirm_url: &self.confirm_url,
            expires_minutes: CONFIRMATION_TTL_MINUTES,
        };
        let message = email::message_from_templates(
            self.to.clone(),
            format!("Confirm your registration: {}", self.title),
            &html,
            &text,
        )?;
        email_sender.send(&message).await
    }
}
