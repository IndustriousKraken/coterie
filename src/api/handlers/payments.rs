//! JSON payment endpoints. Narrowed to:
//!   - the inbound Stripe webhook (`stripe_webhook`),
//!   - the two Stripe.js entry points (`create_setup_intent`,
//!     `save_card`) that the portal frontend `fetch()`-es directly
//!     because Stripe.js needs JSON in / JSON out.
//!
//! Listing, deleting, and default-flag-setting flows live under
//! `/portal/api/payments/cards/*` as HTML fragments for HTMX; the
//! previously-parallel JSON versions of those flows were deleted as
//! vestigial (no frontend caller).
//!
//! All admin-side payment recording lives in `PaymentService` and is
//! reachable via the portal admin UI; the previous JSON `create_manual`
//! / `waive` endpoints were deleted because the portal doesn't use
//! them and external callers shouldn't either (admin actions belong
//! inside Coterie).

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    api::{
        middleware::auth::CurrentUser,
        state::{client_ip, MoneyLimiter, WebhookFailureLimiter},
    },
    config::Settings,
    domain::{NotificationKind, SavedCard},
    error::{AppError, Result},
    integrations::{IntegrationEvent, IntegrationManager},
    payments::{StripeClient, WebhookDispatcher},
    repository::SavedCardRepository,
    service::{audit_service::AuditService, billing_service::BillingService},
};

pub async fn stripe_webhook(
    State(webhook_dispatcher): State<Option<Arc<WebhookDispatcher>>>,
    State(billing_service): State<Arc<BillingService>>,
    State(integration_manager): State<Arc<IntegrationManager>>,
    State(settings): State<Arc<Settings>>,
    State(failure_limiter): State<WebhookFailureLimiter>,
    headers: HeaderMap,
    body: String,
) -> Result<impl IntoResponse> {
    let dispatcher = match webhook_dispatcher.as_ref() {
        Some(d) => d,
        None => return Ok(StatusCode::SERVICE_UNAVAILABLE),
    };

    // Get Stripe signature from headers
    let stripe_signature = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::BadRequest("Missing Stripe signature".to_string()))?;

    // The webhook handler needs BillingService to re-schedule auto-renew
    // charges when an enrolled member pays early via Checkout (otherwise
    // the queued ScheduledPayment fires at the wrong time and double-
    // charges them).
    let billing_service_ref = billing_service.as_ref();

    // A signature failure usually means either Stripe rotated the
    // webhook secret and we still have the old one, or something is
    // forging requests at this endpoint — so an operator is told.
    //
    // Anyone can cause that failure, so what it costs is bounded three
    // ways: the per-IP failure budget below, the per-kind alert throttle
    // in `IntegrationManager`, and `enqueue`, which keeps SMTP and
    // Discord off this request. The budget is consulted only after
    // verification has failed; a valid webhook never meets it.
    if let Err(e) = dispatcher
        .handle_webhook(&body, stripe_signature, &billing_service_ref)
        .await
    {
        let alert = if matches!(&e, AppError::BadRequest(msg) if msg.contains("Invalid signature"))
        {
            Some((
                "Stripe webhook signature failed".to_string(),
                "A Stripe webhook arrived with an invalid signature. \
                 If you recently rotated the webhook secret in Stripe, \
                 update it at /portal/admin/settings/stripe (it takes \
                 effect immediately, no restart). If you didn't rotate \
                 anything, someone may be forging webhooks at \
                 /api/payments/webhook/stripe."
                    .to_string(),
            ))
        } else if matches!(&e, AppError::BadRequest(msg) if msg.contains("clock drift")) {
            // Without this alert, a >5min server clock skew would
            // silently reject every Stripe webhook (signature is
            // tied to the timestamp). Members would pay successfully
            // but dues / refunds wouldn't update on our side until
            // someone notices.
            Some((
                "Stripe webhook rejected — clock drift".to_string(),
                format!(
                    "A Stripe webhook was rejected because the server's \
                     clock has drifted more than Stripe's tolerance (~5 \
                     min) from real time. Until this is fixed, EVERY \
                     webhook will fail and payments will not be \
                     processed. Check NTP / time sync on the host. \
                     Error detail: {}",
                    e,
                ),
            ))
        } else {
            None
        };
        if let Some((subject, body)) = alert {
            let ip = client_ip(&headers, settings.server.trust_forwarded_for());
            if !failure_limiter
                .0
                .check_and_record(ip, "stripe_webhook.rejected")
            {
                return Err(AppError::TooManyRequests);
            }
            integration_manager.enqueue(IntegrationEvent::AdminAlert {
                kind: NotificationKind::StripeWebhookRejected,
                subject,
                body,
            });
        }
        return Err(e);
    }

    Ok(StatusCode::OK)
}

// ============================================================
// Saved Card (Payment Method) Handlers
// ============================================================

#[derive(Debug, Serialize)]
pub struct SetupIntentResponse {
    pub client_secret: String,
}

#[derive(Debug, Serialize)]
pub struct SavedCardResponse {
    pub id: Uuid,
    pub display_name: String,
    pub exp_display: String,
    pub is_default: bool,
    pub is_expired: bool,
}

impl From<SavedCard> for SavedCardResponse {
    fn from(card: SavedCard) -> Self {
        SavedCardResponse {
            id: card.id,
            display_name: card.display_name(),
            exp_display: card.exp_display(),
            is_default: card.is_default,
            is_expired: card.is_expired(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SaveCardRequest {
    pub stripe_payment_method_id: String,
    pub set_as_default: Option<bool>,
}

/// Create a SetupIntent for adding a new payment method
pub async fn create_setup_intent(
    State(settings): State<Arc<Settings>>,
    State(money_limiter): State<MoneyLimiter>,
    State(stripe_client): State<Option<Arc<StripeClient>>>,
    Extension(user): Extension<CurrentUser>,
    headers: HeaderMap,
) -> Result<Json<SetupIntentResponse>> {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !money_limiter.0.check_and_record(ip, "api.setup_intent") {
        return Err(AppError::TooManyRequests);
    }

    let stripe_client = stripe_client.as_ref().ok_or_else(|| {
        AppError::ServiceUnavailable("Payment processing not configured".to_string())
    })?;

    let client_secret = stripe_client
        .create_setup_intent(user.member.id, &user.member.email, &user.member.full_name)
        .await?;

    Ok(Json(SetupIntentResponse { client_secret }))
}

/// Save a payment method after SetupIntent succeeds
#[allow(clippy::too_many_arguments)]
pub async fn save_card(
    State(settings): State<Arc<Settings>>,
    State(money_limiter): State<MoneyLimiter>,
    State(stripe_client): State<Option<Arc<StripeClient>>>,
    State(saved_card_repo): State<Arc<dyn SavedCardRepository>>,
    State(billing_service): State<Arc<BillingService>>,
    State(audit_service): State<Arc<AuditService>>,
    Extension(user): Extension<CurrentUser>,
    headers: HeaderMap,
    Json(request): Json<SaveCardRequest>,
) -> Result<(StatusCode, Json<SavedCardResponse>)> {
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());
    if !money_limiter.0.check_and_record(ip, "api.save_card") {
        return Err(AppError::TooManyRequests);
    }

    let stripe_client = stripe_client.as_ref().ok_or_else(|| {
        AppError::ServiceUnavailable("Payment processing not configured".to_string())
    })?;

    // Get card details from Stripe
    let card_details = stripe_client
        .get_payment_method_details(&request.stripe_payment_method_id)
        .await?;

    // Cross-member PM stapling guard. Stripe's PaymentMethod attaches
    // to exactly one Customer; a PM ID belonging to another member's
    // Customer would let the requester surface that card's last4 +
    // brand in their own saved-cards list. Refuse unless the PM
    // belongs to THIS member's Stripe Customer (or is unattached,
    // which is the normal SetupIntent state — confirmCardSetup
    // attaches it during this flow).
    let member_customer_id = user.member.stripe_customer_id.as_deref();
    match (card_details.customer_id.as_deref(), member_customer_id) {
        (None, _) => { /* fresh SetupIntent PM, attached to this member's customer momentarily */ }
        (Some(pm_cust), Some(my_cust)) if pm_cust == my_cust => { /* match */ }
        _ => return Err(AppError::Forbidden),
    }

    // Check if this is the first card (will be default)
    let existing_cards = saved_card_repo.find_by_member(user.member.id).await?;
    let is_default = existing_cards.is_empty() || request.set_as_default.unwrap_or(false);

    // Create the saved card record
    let card = SavedCard {
        id: Uuid::new_v4(),
        member_id: user.member.id,
        stripe_payment_method_id: request.stripe_payment_method_id,
        card_last_four: card_details.last_four,
        card_brand: card_details.brand,
        exp_month: card_details.exp_month,
        exp_year: card_details.exp_year,
        is_default,
        // ponytail: interactively-added cards don't record a fingerprint
        // (the SetupIntent detail lookup doesn't surface one); the Stripe
        // backfill is the only writer that de-dups on it.
        fingerprint: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };

    let card = saved_card_repo.create(card).await?;

    // If this card is default and there were existing cards, clear other defaults
    if is_default && !existing_cards.is_empty() {
        saved_card_repo.set_default(user.member.id, card.id).await?;
    }

    // If the member is on a Stripe-managed subscription, this card
    // save is the trigger to migrate them to Coterie-managed
    // auto-renew. Best-effort: log on failure but don't bounce the
    // save itself — the card IS in Coterie's table either way, and
    // an admin can finish the migration manually if needed.
    if user.member.billing_mode == crate::domain::BillingMode::StripeSubscription {
        match billing_service
            .auto_renew
            .migrate_to_coterie_managed(user.member.id)
            .await
        {
            Ok(true) => {
                audit_service
                    .log(
                        Some(user.member.id),
                        "migrate_stripe_to_coterie",
                        "member",
                        &user.member.id.to_string(),
                        None,
                        Some("triggered by save_card"),
                        None,
                    )
                    .await;
            }
            Ok(false) => {} // Wasn't actually on stripe_sub by the time we ran; harmless.
            Err(e) => {
                tracing::error!(
                    "Card saved for member {} but stripe→coterie migration failed: {}",
                    user.member.id,
                    e,
                );
            }
        }
    }

    Ok((StatusCode::CREATED, Json(card.into())))
}
