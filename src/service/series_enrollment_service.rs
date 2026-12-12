//! Enrollment in a paid class — one payment buys a place in every
//! remaining session of a bounded recurring series.
//!
//! This is a41's seat machinery at series scope, not a second state
//! machine. The ordering is identical and for the identical reason:
//!
//!   - the place is claimed BEFORE the Checkout session is created, so a
//!     full class can never mint a session and turn a rejected click into
//!     a refund incident;
//!   - if the session can't be created, the claim is released;
//!   - the enrollment is confirmed by the webhook, never by the browser's
//!     return to `success_url`.
//!
//! What a confirmed enrollment BUYS is `event_attendance` rows — one per
//! occurrence that has not yet started. That is the whole design: rosters,
//! check-in, reminders, and iCal keep reading one table, and "who is
//! coming on week three" has exactly one answer. Occurrences that already
//! started are never back-filled, because a roster asserting attendance at
//! a session that already happened is a lie check-in data would inherit.
//! Which is why a pass is only sellable while at least one session has not
//! started: a purchase past that point would buy zero attendance rows.
//!
//! Visibility lives on each occurrence, and the occurrences of one class
//! can differ. So a class is always read through one person's view of it
//! ([`class_sessions`]): the sessions that person may see are the ones
//! they are shown, the ones a pass is sold against, and the ones they are
//! seated on. Nothing here reads "the class's visibility" off one
//! occurrence on behalf of the rest.
//!
//! The free functions at the bottom exist because the completion webhook
//! and the refund path need this logic too, and the dispatcher is built by
//! `StripeHandle` before any service exists. They take repositories, so
//! there is one implementation of "confirm and seat" rather than two.

use std::sync::Arc;

use uuid::Uuid;

use crate::{
    domain::{
        AttendanceStatus, Attendee, Event, EventSeries, EventViewer, Member, MemberStatus,
        PaymentStatus, StripeRef, MAX_PAYMENT_CENTS,
    },
    error::{AppError, Result},
    payments::StripeHandle,
    repository::{
        EventRepository, EventSeriesRepository, MemberRepository, PaymentRepository,
        SeriesEnrollmentRepository,
    },
    service::event_registration_service::{guest_attendee, RegistrationOutcome},
};

pub struct SeriesEnrollmentService {
    event_repo: Arc<dyn EventRepository>,
    enrollment_repo: Arc<dyn SeriesEnrollmentRepository>,
    payment_repo: Arc<dyn PaymentRepository>,
    /// Read `current()` per call so a portal key rotation reaches this
    /// path without a restart, same as every other money path.
    stripe_handle: Arc<StripeHandle>,
    base_url: String,
}

impl SeriesEnrollmentService {
    pub fn new(
        event_repo: Arc<dyn EventRepository>,
        enrollment_repo: Arc<dyn SeriesEnrollmentRepository>,
        payment_repo: Arc<dyn PaymentRepository>,
        stripe_handle: Arc<StripeHandle>,
        base_url: String,
    ) -> Self {
        Self {
            event_repo,
            enrollment_repo,
            payment_repo,
            stripe_handle,
            base_url,
        }
    }

    /// Enroll `member` in `series`, charging when the class has a member
    /// pass price. `class_title` names the class on the Checkout line item
    /// and the receipt — it comes from an occurrence the member may see
    /// ([`class_title`]), since a series row carries no title of its own.
    pub async fn enroll(
        &self,
        member: &Member,
        series: &EventSeries,
        class_title: &str,
    ) -> Result<RegistrationOutcome> {
        let viewer = EventViewer::of(member);
        self.require_remaining_session(series.id, viewer).await?;

        // Mirrors the single-event rule: only Active/Honorary members
        // register. Checked here as well as in middleware so a future
        // non-portal caller can't claim a place for an expired member.
        if !matches!(member.status, MemberStatus::Active | MemberStatus::Honorary) {
            return Err(AppError::BadRequest(
                "Only active members can enroll in a class".to_string(),
            ));
        }

        let enrollee = Attendee::Member(member.id);
        if !series.is_paid_class() {
            return self
                .enroll_free(series, &enrollee, viewer, Event::is_paid_for_members)
                .await;
        }
        self.hold_and_charge(series, &enrollee, series.member_price_cents, class_title)
            .await
    }

    /// Enroll a guest (non-member) at the guest pass price.
    ///
    /// The supplied email is NEVER looked up against the member
    /// directory, for the reason a42 records: matching it would let anyone
    /// write an enrollment and a payment into a named member's account by
    /// typing their address. Callers own the protections in front of this
    /// (proof that the caller holds `email`, see
    /// `guest_registration_service`) and the `publicly_enrollable` check —
    /// this method is the money, not the door.
    pub async fn enroll_guest(
        &self,
        series: &EventSeries,
        class_title: &str,
        name: &str,
        email: &str,
    ) -> Result<RegistrationOutcome> {
        self.require_remaining_session(series.id, EventViewer::Guest)
            .await?;

        let enrollee = guest_attendee(name, email)?;
        if !series.is_paid_for_guests() {
            return self
                .enroll_free(
                    series,
                    &enrollee,
                    EventViewer::Guest,
                    Event::is_paid_for_guests,
                )
                .await;
        }
        self.hold_and_charge(series, &enrollee, series.guest_price_cents, class_title)
            .await
    }

    /// The refusals [`Self::enroll_guest`] gives whichever address asks:
    /// a class with no session left, or a guest price with no payment
    /// processor to take it. Read-only; the class-scope twin of
    /// `EventRegistrationService::check_guest_door`.
    pub async fn check_guest_door(&self, series: &EventSeries) -> Result<()> {
        self.require_remaining_session(series.id, EventViewer::Guest)
            .await?;
        if series.is_paid_for_guests() && self.stripe_handle.current().client.is_none() {
            return Err(AppError::ServiceUnavailable(
                "Payment processing is not configured".to_string(),
            ));
        }
        Ok(())
    }

    /// The floor under flat pricing: a pass is sellable to `viewer` only
    /// while at least one session they may see has not started. Past that
    /// point a confirmed pass would seat the buyer on nothing —
    /// `seat_future_occurrences` skips every started occurrence, and
    /// every one the buyer may not see — which is money taken for a seat
    /// that does not exist. Sessions still to come for other people do
    /// not change the answer, or its wording.
    ///
    /// Tested on the derived UTC instant, never the naive `start_time`,
    /// for the same timezone reason `seat_future_occurrences` documents.
    ///
    /// The buyer-facing entry points call this; the admin at-the-door /
    /// comp path deliberately does not, on the same grounds it already
    /// bypasses the capacity guard, and neither does the completion
    /// webhook, which must still settle a checkout started while a
    /// session remained.
    async fn require_remaining_session(&self, series_id: Uuid, viewer: EventViewer) -> Result<()> {
        let sessions = class_sessions(&*self.event_repo, series_id, viewer).await?;
        if !sessions_remaining(&sessions).is_empty() {
            return Ok(());
        }
        Err(AppError::BadRequest(
            "This class has finished — every session has already started, so there is \
             nothing left to enroll in."
                .to_string(),
        ))
    }

    /// Free class: claim through the capacity guard, then confirm. No
    /// payment row and no Checkout session — the same short-circuit a41's
    /// free path takes, with the capacity check kept because a free door
    /// is exactly where place-squatting shows up.
    ///
    /// Refused when a session still to come for them carries its own price
    /// for this kind of enrollee (`session_is_paid`): a free pass would
    /// seat them on it without that price ever being charged.
    async fn enroll_free(
        &self,
        series: &EventSeries,
        enrollee: &Attendee,
        viewer: EventViewer,
        session_is_paid: fn(&Event) -> bool,
    ) -> Result<RegistrationOutcome> {
        let sessions = class_sessions(&*self.event_repo, series.id, viewer).await?;
        if sessions_remaining(&sessions)
            .into_iter()
            .any(session_is_paid)
        {
            return Err(AppError::BadRequest(
                "This class is priced per session — register for each session instead.".to_string(),
            ));
        }

        // Re-submitting returns the existing enrollment rather than
        // resetting it — claiming again would drop a confirmed enrollment
        // back to `PendingPayment`.
        if let Some(existing) = self.enrollment_repo.find(series.id, enrollee).await? {
            if existing.status == AttendanceStatus::Registered {
                return Ok(RegistrationOutcome::Registered);
            }
        }

        self.enrollment_repo
            .claim(series.id, enrollee, series.max_enrollments)
            .await?;
        self.enrollment_repo.register(series.id, enrollee).await?;
        seat_future_occurrences(&*self.event_repo, series.id, enrollee, viewer, None).await?;
        Ok(RegistrationOutcome::Registered)
    }

    /// The paid path: double-charge guard → claim the place → mint the
    /// Checkout session → link the payment, releasing the claim if the
    /// session can't be created. Same ordering as a single paid seat.
    async fn hold_and_charge(
        &self,
        series: &EventSeries,
        enrollee: &Attendee,
        price_cents: i64,
        class_title: &str,
    ) -> Result<RegistrationOutcome> {
        // A priced class must be bounded. Re-checked here (not only in the
        // admin form) because the row could have been written by hand, and
        // selling an unbounded class is the failure this rule exists for.
        crate::domain::validate_pass_pricing(&series.pricing(), series.until_date)
            .map_err(AppError::BadRequest)?;

        if price_cents > MAX_PAYMENT_CENTS {
            return Err(AppError::BadRequest(format!(
                "Class price exceeds the ${} cap on a single payment",
                MAX_PAYMENT_CENTS / 100,
            )));
        }

        let payer = enrollee.as_payer();

        // Double-charge guard, keyed on (series, member) or (series, guest
        // email). Double-clicking and the back button are the realistic
        // ways somebody gets billed twice.
        if let Some(existing) = self
            .payment_repo
            .find_series_pass_payment(series.id, &payer)
            .await?
        {
            match existing.status {
                // Already paid: charge nothing, keep the enrollment.
                PaymentStatus::Completed => return Ok(RegistrationOutcome::Registered),
                // A checkout is in flight: hand back that session rather
                // than minting a second one (and a second enrollment).
                PaymentStatus::Pending => {
                    if let Some(url) = self.in_flight_session_url(&existing.external_id).await {
                        return Ok(RegistrationOutcome::Checkout { url });
                    }
                    return Err(AppError::BadRequest(
                        "A checkout for this class is already in progress. Finish it, or wait \
                         a few minutes for it to expire and try again."
                            .to_string(),
                    ));
                }
                // Refunded (or anything else non-Failed): the enrollment
                // was cancelled with the refund, so this is a fresh
                // purchase and falls through.
                _ => {}
            }
        }

        // Claim FIRST. Race-safe and capacity-enforcing; a full class
        // returns BadRequest before any money is involved.
        self.enrollment_repo
            .claim(series.id, enrollee, series.max_enrollments)
            .await?;

        let runtime = self.stripe_handle.current();
        let Some(stripe_client) = runtime.client.as_ref() else {
            self.release(series.id, enrollee).await;
            return Err(AppError::ServiceUnavailable(
                "Payment processing is not configured".to_string(),
            ));
        };

        let session = stripe_client
            .create_series_pass_checkout_session(
                &payer,
                series.id,
                class_title,
                price_cents,
                self.return_url(series.id, enrollee),
                self.return_url(series.id, enrollee),
            )
            .await;

        let (url, payment_id) = match session {
            Ok(v) => v,
            Err(e) => {
                // The place can never be paid for now, so it must not keep
                // holding capacity.
                self.release(series.id, enrollee).await;
                return Err(e);
            }
        };

        // Link last. An unlinked PendingPayment enrollment still holds its
        // place (see HELD_ENROLLMENT_PREDICATE) — that's what stops two
        // buyers racing for the last place from both winning — so a
        // failure here leaves a held place an admin must release from the
        // class roster. Logged rather than propagated: the session exists
        // and they may already be paying.
        if let Err(e) = self
            .enrollment_repo
            .link_payment(series.id, enrollee, payment_id)
            .await
        {
            tracing::error!(
                "Series {} enrollment for {:?} could not be linked to payment {}: {}",
                series.id,
                enrollee,
                payment_id,
                e,
            );
        }

        Ok(RegistrationOutcome::Checkout { url })
    }

    /// Where Stripe sends the browser back to. A member lands on the
    /// portal's event list; a guest has no portal, so they land back on
    /// the class's public page, which reads their real state from the DB.
    fn return_url(&self, series_id: Uuid, enrollee: &Attendee) -> String {
        match enrollee {
            Attendee::Member(_) => format!("{}/portal/events", self.base_url),
            Attendee::Guest { .. } => {
                format!("{}/classes/{}/register", self.base_url, series_id)
            }
        }
    }

    /// Best-effort release. Already on an error path, so a failure here is
    /// logged rather than replacing the original error.
    async fn release(&self, series_id: Uuid, enrollee: &Attendee) {
        if let Err(e) = self.enrollment_repo.release(series_id, enrollee).await {
            tracing::error!(
                "Failed to release claimed enrollment for series {} {:?}: {}",
                series_id,
                enrollee,
                e,
            );
        }
    }

    /// The hosted URL of an already-open Checkout session, or `None` if it
    /// can't be reached. `None` means "don't reuse it".
    async fn in_flight_session_url(&self, external_id: &Option<StripeRef>) -> Option<String> {
        let Some(StripeRef::CheckoutSession(session_id)) = external_id else {
            return None;
        };
        let runtime = self.stripe_handle.current();
        let client = runtime.client.as_ref()?;
        let session = client
            .gateway()
            .retrieve_checkout_session(session_id)
            .await
            .ok()?;
        session.is_open.then_some(session.url).flatten()
    }
}

// ---------------------------------------------------------------------
// Enrollment ↔ attendance, as free functions.
//
// The completion webhook and the refund path both run these, and the
// webhook dispatcher is constructed by `StripeHandle` before any service
// exists. Taking repositories rather than a service keeps ONE
// implementation of each transition instead of a service copy and a
// dispatcher copy that drift.
// ---------------------------------------------------------------------

/// The sessions of class `series_id` that `viewer` may see, in order.
///
/// The one reading of a class's occurrences for anyone but an admin
/// working in the admin surface. What a person is shown, what a pass is
/// sold against and where they are seated all come from this list, so
/// the three cannot disagree about a session — the visibility rule
/// itself is [`Event::visible_to`].
pub async fn class_sessions(
    event_repo: &dyn EventRepository,
    series_id: Uuid,
    viewer: EventViewer,
) -> Result<Vec<Event>> {
    let mut sessions = event_repo.list_series_occurrences(series_id).await?;
    sessions.retain(|session| session.visible_to(viewer));
    Ok(sessions)
}

/// How `enrollee` sees events: a guest as a guest, a member by their
/// current role. A member row that cannot be loaded is read as an
/// ordinary member, so a failed lookup never widens what they are
/// seated on.
pub async fn viewer_of(member_repo: &dyn MemberRepository, enrollee: &Attendee) -> EventViewer {
    match enrollee {
        Attendee::Guest { .. } => EventViewer::Guest,
        Attendee::Member(member_id) => match member_repo.find_by_id(*member_id).await {
            Ok(Some(member)) => EventViewer::of(&member),
            Ok(None) => EventViewer::Member,
            Err(e) => {
                tracing::error!("Member lookup failed for enrollee {}: {}", member_id, e);
                EventViewer::Member
            }
        },
    }
}

/// Seat `enrollee` on every occurrence of `series_id` that has not yet
/// started and that they may see (`viewer` — see [`viewer_of`]), linked
/// to `payment_id` when there is one.
///
/// "Not yet started" is tested on the derived UTC instant, not the stored
/// wall-clock, so a non-UTC org's evening session doesn't drop out of the
/// future by the org's offset.
///
/// Attendance created here is deliberately NOT re-checked against the
/// occurrence's `max_attendees`: the place was bought at series scope, and
/// bouncing a pass-holder at session four would be money taken for a seat
/// that does not exist — the exact failure paid events exist to prevent.
pub async fn seat_future_occurrences(
    event_repo: &dyn EventRepository,
    series_id: Uuid,
    enrollee: &Attendee,
    viewer: EventViewer,
    payment_id: Option<Uuid>,
) -> Result<()> {
    let sessions = class_sessions(event_repo, series_id, viewer).await?;
    for occurrence in sessions_remaining(&sessions) {
        seat(event_repo, occurrence.id, enrollee, payment_id).await?;
    }
    Ok(())
}

async fn seat(
    event_repo: &dyn EventRepository,
    event_id: Uuid,
    enrollee: &Attendee,
    payment_id: Option<Uuid>,
) -> Result<()> {
    event_repo.register_attendance(event_id, enrollee).await?;
    if let Some(payment_id) = payment_id {
        event_repo
            .link_payment(event_id, enrollee, payment_id)
            .await?;
    }
    Ok(())
}

/// Confirm the enrollment holding `payment_id` and materialize its
/// attendance. Returns the enrollment when THIS call confirmed it, and
/// `None` when there was nothing to confirm (no such enrollment, or it was
/// already confirmed / cancelled) — which is what makes a Stripe redelivery
/// a no-op.
pub async fn confirm_enrollment_for_payment(
    enrollment_repo: &dyn SeriesEnrollmentRepository,
    event_repo: &dyn EventRepository,
    member_repo: &dyn MemberRepository,
    payment_id: Uuid,
) -> Result<Option<crate::domain::SeriesEnrollment>> {
    if !enrollment_repo.confirm_for_payment(payment_id).await? {
        return Ok(None);
    }
    let Some(enrollment) = enrollment_repo.find_by_payment(payment_id).await? else {
        return Ok(None);
    };
    seat_future_occurrences(
        event_repo,
        enrollment.series_id,
        &enrollment.enrollee,
        viewer_of(member_repo, &enrollment.enrollee).await,
        Some(payment_id),
    )
    .await?;
    Ok(Some(enrollment))
}

/// Cancel the enrollment holding `payment_id` and its attendance for
/// occurrences that have not yet started. The refund path.
///
/// Attendance for occurrences that already happened is RETAINED: it is a
/// record of who was present, and a later financial event does not get to
/// rewrite it.
///
/// Reads every occurrence, not the enrollee's view of the class: a seat
/// taken on a session that was hidden from them afterwards is still
/// theirs to give back.
pub async fn cancel_enrollment_for_payment(
    enrollment_repo: &dyn SeriesEnrollmentRepository,
    event_repo: &dyn EventRepository,
    payment_id: Uuid,
) -> Result<()> {
    let Some(enrollment) = enrollment_repo.find_by_payment(payment_id).await? else {
        return Ok(());
    };
    enrollment_repo.cancel_for_payment(payment_id).await?;

    let now = chrono::Utc::now();
    for occurrence in event_repo
        .list_series_occurrences(enrollment.series_id)
        .await?
    {
        if occurrence.start_utc() <= now {
            continue;
        }
        event_repo
            .cancel_attendance(occurrence.id, &enrollment.enrollee)
            .await?;
    }
    Ok(())
}

/// The sessions a pass bought now would still cover: those that have
/// not started. Tested on the derived UTC instant, for the reason
/// [`seat_future_occurrences`] documents.
pub fn sessions_remaining(occurrences: &[Event]) -> Vec<&Event> {
    let now = chrono::Utc::now();
    occurrences.iter().filter(|o| o.start_utc() > now).collect()
}

/// The series and the sessions a guest may see, but only when the public
/// may enroll.
///
/// One rule, one home: [`crate::domain::EventSeries::publicly_enrollable`]
/// read against the occurrences, since a series row carries no visibility
/// of its own. The list returned is [`class_sessions`] for a guest and is
/// never empty — a class with no public session is not enrollable, there
/// being nothing to sell — and it is all a caller gets to name the class,
/// list its dates or count what remains, so a session a guest may not
/// see cannot reach the page, the email or the Checkout line item.
pub async fn load_enrollable(
    event_repo: &dyn EventRepository,
    series_repo: &dyn EventSeriesRepository,
    series_id: Uuid,
) -> Option<(EventSeries, Vec<Event>)> {
    let series = match series_repo.find_by_id(series_id).await {
        Ok(Some(s)) => s,
        Ok(None) => return None,
        Err(e) => {
            tracing::error!("Class lookup failed for series {}: {}", series_id, e);
            return None;
        }
    };
    let sessions = class_sessions(event_repo, series_id, EventViewer::Guest)
        .await
        .unwrap_or_default();
    series.publicly_enrollable(&sessions).then_some(())?;
    Some((series, sessions))
}

/// The class's name, from the sessions one person may see
/// ([`class_sessions`]). A series row carries no title of its own — the
/// title lives on each occurrence — so the class is named by the first of
/// them. Falls back to a neutral label when there is none, so a checkout
/// line item is never blank.
pub fn title_of(sessions: &[Event]) -> &str {
    sessions
        .first()
        .map(|session| session.title.as_str())
        .unwrap_or("Class")
}

/// [`title_of`] for `viewer`'s sessions of `series_id`. The name goes on
/// a Checkout line item, a payment description and a receipt, so it is
/// read from a session the person paying may see.
pub async fn class_title(
    event_repo: &dyn EventRepository,
    series_id: Uuid,
    viewer: EventViewer,
) -> String {
    let sessions = class_sessions(event_repo, series_id, viewer)
        .await
        .unwrap_or_default();
    title_of(&sessions).to_string()
}

/// Seat every confirmed enrollee of `series_id` who may see `occurrence`
/// on it — the horizon roll-forward's hook. Without this an enrollee
/// silently vanishes from sessions materialized after they enrolled.
pub async fn seat_enrollees_on_occurrence(
    enrollment_repo: &dyn SeriesEnrollmentRepository,
    event_repo: &dyn EventRepository,
    member_repo: &dyn MemberRepository,
    series_id: Uuid,
    occurrence: &Event,
) -> Result<()> {
    for enrollment in enrollment_repo.list_confirmed(series_id).await? {
        if !occurrence.visible_to(viewer_of(member_repo, &enrollment.enrollee).await) {
            continue;
        }
        seat(
            event_repo,
            occurrence.id,
            &enrollment.enrollee,
            enrollment.payment_id,
        )
        .await?;
    }
    Ok(())
}
