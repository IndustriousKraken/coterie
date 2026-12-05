use crate::{
    domain::{Payment, PaymentStatus},
    error::Result,
    integrations::IntegrationEvent,
};

use super::WebhookDispatcher;

impl WebhookDispatcher {
    /// Sync state when a Stripe charge is refunded. Two ways this fires:
    ///
    ///   1. **Admin clicked Refund in Coterie** — our admin handler
    ///      already flipped the Payment row to Refunded and called the
    ///      Stripe API. This is the echo. Idempotent: if the row is
    ///      already Refunded, we no-op.
    ///
    ///   2. **Admin refunded via Stripe's dashboard** — our local row
    ///      is still Completed. Find it (by payment_intent or invoice
    ///      ID, depending on what we stored) and mark Refunded.
    ///
    /// Partial refunds (`amount_refunded < amount`) don't flip the row;
    /// instead we log + dispatch an AdminAlert so an operator can decide
    /// whether to update the local record. Full-refund-only matches the
    /// admin-UI behavior — partial refunds would muddle dues / campaign
    /// totals.
    pub(super) async fn handle_charge_refunded(&self, charge: stripe::Charge) -> Result<()> {
        let charge_amount = charge.amount;
        let amount_refunded = charge.amount_refunded;
        let is_partial = amount_refunded < charge_amount;

        // Try to find the Payment row. New checkout flows upgrade
        // stripe_payment_id from cs_ → pi_ on completion (see
        // handle_successful_payment), so checking pi then invoice
        // covers saved-card (pi_) and Stripe-subscription (in_)
        // payments. Legacy rows still keyed by cs_ fall through to
        // the Stripe-API lookup below.
        let pi_id = charge.payment_intent.as_ref().map(|e| e.id().to_string());
        let invoice_id = charge.invoice.as_ref().map(|e| e.id().to_string());

        let mut payment: Option<Payment> = None;
        if let Some(ref id) = pi_id {
            payment = self.payment_repo.find_by_stripe_id(id).await?;
        }
        if payment.is_none() {
            if let Some(ref id) = invoice_id {
                payment = self.payment_repo.find_by_stripe_id(id).await?;
            }
        }

        // Fallback for legacy cs_ rows: ask Stripe which CheckoutSession
        // owns this PaymentIntent, then match. The list API filters
        // server-side, so this is a single round trip.
        if payment.is_none() {
            if let Some(pi) = pi_id.as_deref() {
                if let Ok(sessions) = self.gateway.list_checkout_sessions_by_intent(pi).await {
                    if let Some(cs_id) = sessions.first() {
                        payment = self.payment_repo.find_by_stripe_id(cs_id).await?;
                    }
                }
            }
        }

        let payment = match payment {
            Some(p) => p,
            None => {
                tracing::warn!(
                    "charge.refunded for charge {} — no matching local Payment (pi={:?}, invoice={:?}). \
                     This may be a checkout-session payment; mark refunded manually if so.",
                    charge.id, pi_id, invoice_id,
                );
                return Ok(());
            }
        };

        if is_partial {
            tracing::warn!(
                "Partial refund on payment {} (refunded {} of {} cents) — \
                 local row left as-is; flag for an operator.",
                payment.id,
                amount_refunded,
                charge_amount,
            );
            // We don't update the row — partial refunds would muddle
            // dues/campaign accounting. Surface to operators so they
            // can decide whether to mark Refunded manually.
            self.integration_manager
                .handle_event(IntegrationEvent::AdminAlert {
                    kind: crate::domain::NotificationKind::PartialRefund,
                    subject: format!(
                        "Partial Stripe refund — payment {} (${:.2} of ${:.2})",
                        payment.id,
                        amount_refunded as f64 / 100.0,
                        charge_amount as f64 / 100.0,
                    ),
                    body: format!(
                        "Stripe charge {} was partially refunded (${:.2} of ${:.2}).\n\n\
                     The local Coterie payment row {} is unchanged — partial \
                     refunds aren't supported in our admin UI because they \
                     muddle dues / campaign accounting.\n\n\
                     The member's dues window was NOT adjusted. A full \
                     refund gives back the dues that payment granted; a \
                     partial one can't, because a half-refunded term is \
                     not obviously half a membership. If this payment was \
                     membership dues, the window is yours to correct.\n\n\
                     If this was intentional, mark the payment Refunded \
                     manually in the DB and adjust dues / campaign totals \
                     to match. Otherwise investigate who issued the \
                     partial refund in Stripe's dashboard.",
                        charge.id,
                        amount_refunded as f64 / 100.0,
                        charge_amount as f64 / 100.0,
                        payment.id,
                    ),
                })
                .await;
            return Ok(());
        }

        if matches!(payment.status, PaymentStatus::Refunded) {
            // Echo from our own admin-button refund. Already handled.
            tracing::debug!(
                "charge.refunded echo for already-Refunded payment {}",
                payment.id
            );
            return Ok(());
        }

        // Out-of-band full refund. Flip to Refunded.
        self.payment_repo.mark_refunded(payment.id).await?;

        // A refunded event fee releases its seat: a member doesn't keep
        // a confirmed seat for an event whose fee went back to them.
        // Reached only on the out-of-band path — the admin refund route
        // cancels the seat itself and its echo returns above.
        if let Some(event_id) = payment.kind.event_id() {
            self.event_repo.cancel_seat_for_payment(payment.id).await?;
            self.audit_service
                .log(
                    None,
                    "event_registration_refunded",
                    "event",
                    &event_id.to_string(),
                    None,
                    Some(&format!(
                        "${:.2} refunded via Stripe dashboard — payment {}",
                        payment.amount_cents as f64 / 100.0,
                        payment.id,
                    )),
                    Some(super::STRIPE_WEBHOOK_SOURCE),
                )
                .await;
        }

        // A refunded class pass cancels the enrollment and the attendance
        // rows for sessions that haven't started. Past sessions keep their
        // rows: they record who was there, and a later financial event
        // doesn't get to rewrite that.
        if let Some(series_id) = payment.kind.series_id() {
            crate::service::series_enrollment_service::cancel_enrollment_for_payment(
                &*self.enrollment_repo,
                &*self.event_repo,
                payment.id,
            )
            .await?;
            self.audit_service
                .log(
                    None,
                    "series_enrollment_refunded",
                    "event_series",
                    &series_id.to_string(),
                    None,
                    Some(&format!(
                        "${:.2} refunded via Stripe dashboard — payment {}",
                        payment.amount_cents as f64 / 100.0,
                        payment.id,
                    )),
                    Some(super::STRIPE_WEBHOOK_SOURCE),
                )
                .await;
        }

        // A refunded membership payment gives back the dues extension it
        // granted, the same rule as the two branches above: a member
        // doesn't keep a membership whose fee went back to them. Not
        // gated on payment kind — the repository retracts only what a
        // payment actually extended, so a fee, a pass, or a membership
        // that never extended dues all no-op here.
        match self.payment_repo.retract_dues_for_payment(payment.id).await {
            Ok(Some((member_id, seconds))) => {
                self.audit_service
                    .log(
                        None,
                        "membership_dues_retracted",
                        "member",
                        &member_id.to_string(),
                        None,
                        Some(
                            &crate::service::payment_admin_service::dues_retraction_detail(
                                payment.id, seconds,
                            ),
                        ),
                        Some(super::STRIPE_WEBHOOK_SOURCE),
                    )
                    .await;
            }
            Ok(None) => {}
            Err(e) => {
                // The money is already back; a stale dues window is the
                // lesser problem and an admin can correct it by hand.
                tracing::error!(
                    "Marked payment {} Refunded but could not retract its dues extension: {}",
                    payment.id,
                    e,
                );
            }
        }

        tracing::info!(
            "Synced refund from Stripe dashboard: payment {} marked Refunded (charge {})",
            payment.id,
            charge.id,
        );

        Ok(())
    }
}
