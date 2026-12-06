//! The public signup funnel: `POST /public/signup`, the payment-mode
//! abandoned-checkout retry, and the Stripe Checkout session creation
//! shared by the retry and the verify-time path.
//!
//! The endpoint does not say whether an email address already has an
//! account. A new address and a registered one get the same status and
//! the same body; what differs is the mail the address receives (see
//! `MemberService::queue_verification_email` and
//! `MemberService::notify_signup_attempt`).

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    api::{
        middleware::bot_challenge::BotChallengeVerifier,
        state::{CredentialLimiter, LoginLimiter, MoneyLimiter},
    },
    auth::AuthService,
    config::Settings,
    domain::{
        configurable_types::MembershipTypeConfig, CreateMemberRequest, Member, MemberStatus,
        PaymentStatus,
    },
    error::{AppError, Result},
    payments::StripeClient,
    repository::{MemberRepository, PaymentRepository},
    service::{
        member_service::MemberService,
        membership_type_service::MembershipTypeService,
        settings_service::{stripe_keys, SettingsService, SignupMode},
    },
};

#[derive(Debug, Deserialize, ToSchema)]
pub struct SignupRequest {
    pub email: String,
    /// 1 to 100 characters from letters, digits, `.`, `_` and `-`.
    pub username: String,
    pub full_name: String,
    pub password: String,
    /// Slug of the membership type to assign (e.g. `member`,
    /// `student`). Omit to take the org's default — the first
    /// `is_active` row in `membership_types` ordered by `sort_order`.
    pub membership_type_slug: Option<String>,
    /// Bot-challenge token from the marketing site's CAPTCHA widget.
    /// Required when the org has configured a provider; ignored when
    /// `bot_challenge.provider = "disabled"`. See the `bot_challenge`
    /// settings (migration 041) and `DynamicBotChallengeVerifier`.
    #[serde(default)]
    pub captcha_token: Option<String>,
}

/// Carries no member id: one would tell a new signup from a request
/// naming an address that already has an account.
#[derive(Debug, Serialize, ToSchema)]
pub struct SignupResponse {
    /// Always `Pending`.
    pub status: MemberStatus,
    pub message: String,
    /// Present only on the payment-mode abandoned-checkout retry (an
    /// existing, email-verified Pending member proving their password):
    /// redirect the browser here to resume/complete the Stripe Checkout.
    /// Every other answer omits it — the Stripe surface is deferred until
    /// the member verifies their email (then the verify handler initiates
    /// checkout and redirects to it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout_url: Option<String>,
}

type SignupAnswer = (StatusCode, Json<SignupResponse>);

/// The answer to every accepted signup that is not the owner's checkout
/// retry: a new account, and an address that already had one.
fn accepted(signup_mode: SignupMode) -> SignupAnswer {
    let message = if signup_mode == SignupMode::Payment {
        "Registration successful. Please check your email to verify your address and \
         continue to payment."
    } else {
        "Registration successful. Please check your email to verify your account."
    };
    (
        StatusCode::CREATED,
        Json(SignupResponse {
            status: MemberStatus::Pending,
            message: message.to_string(),
            checkout_url: None,
        }),
    )
}

fn username_taken() -> AppError {
    AppError::Conflict("Registration failed: that username is already in use".to_string())
}

#[utoipa::path(
    post,
    path = "/public/signup",
    tag = "public",
    request_body = SignupRequest,
    responses(
        (status = 201, description = "Accepted. Returned both for a new signup and for an \
            email address that already has an account; the two are deliberately \
            indistinguishable (same status, same body, no member id). A new signup is \
            emailed a verification link. An address that already has an account is emailed \
            a notice with sign-in and password-reset links instead, and nothing is created. \
            Tell the visitor to check their email in both cases. No `checkout_url` — in \
            payment mode the Stripe Checkout is initiated only after the member verifies \
            their email", body = SignupResponse),
        (status = 200, description = "Payment-mode retry by the account's owner: the email \
            belongs to a Pending signup with a verified email and no completed payment, and \
            the password verified. `checkout_url` resumes or creates the Checkout \
            session", body = SignupResponse),
        (status = 400, description = "Invalid email, username or membership type, or weak \
            password"),
        (status = 409, description = "Username already in use. Never returned for an email \
            address"),
        (status = 429, description = "Rate limited (per-IP money limiter, both signup modes)"),
    ),
)]
#[allow(clippy::too_many_arguments)]
pub async fn signup(
    State(member_repo): State<Arc<dyn MemberRepository>>,
    State(member_service): State<Arc<MemberService>>,
    State(membership_type_service): State<Arc<MembershipTypeService>>,
    State(bot_challenge_verifier): State<Arc<dyn BotChallengeVerifier>>,
    State(settings): State<Arc<Settings>>,
    State(settings_service): State<Arc<SettingsService>>,
    State(db_pool): State<SqlitePool>,
    State(money_limiter): State<MoneyLimiter>,
    State(login_limiter): State<LoginLimiter>,
    State(stripe_client): State<Option<Arc<StripeClient>>>,
    State(payment_repo): State<Arc<dyn PaymentRepository>>,
    headers: HeaderMap,
    Json(request): Json<SignupRequest>,
) -> Result<SignupAnswer> {
    let signup_mode = settings_service.signup_mode().await;
    let ip = crate::api::state::client_ip(&headers, settings.server.trust_forwarded_for());

    // Rate limit FIRST (before the bot challenge, so a bursting IP can't
    // burn the provider's quota), mirroring /public/donate. Applied in
    // BOTH modes: payment mode caps card-testing on the Stripe Checkout
    // side-effect; approval mode caps mass account creation and the
    // verification-email amplification each signup triggers — the bot
    // challenge defaults to disabled, so this is the only remaining
    // control out of the box.
    if !money_limiter.0.check_and_record(ip, "public.signup") {
        return Err(AppError::TooManyRequests);
    }

    // Bot-challenge verification BEFORE any work. Fail closed: if the
    // org has configured a provider, every request must carry a token
    // the provider verifies. The DisabledVerifier is a no-op so dev
    // setups don't break.
    if bot_challenge_verifier
        .verify("public/signup", request.captcha_token.as_deref(), Some(ip))
        .await
        .is_err()
    {
        return Err(AppError::Forbidden);
    }

    // Bound and validate the free-text fields before persisting. This
    // is an unauthenticated endpoint, so unbounded/empty input is a
    // storage-abuse vector. Caps mirror the public-donate handler.
    let email = request.email.trim();
    let username = request.username.trim();
    let full_name = request.full_name.trim();
    if email.is_empty()
        || !email.contains('@')
        || email.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(AppError::BadRequest("Valid email is required".to_string()));
    }
    if email.len() > 254 {
        return Err(AppError::BadRequest("Email too long".to_string()));
    }
    if full_name.is_empty() {
        return Err(AppError::BadRequest("Full name is required".to_string()));
    }
    if full_name.len() > 200 {
        return Err(AppError::BadRequest("Full name too long".to_string()));
    }
    crate::domain::validate_username(username)
        .map_err(|reason| AppError::BadRequest(reason.to_string()))?;

    // Validate password strength
    if let Err(rule) = crate::auth::validate_password_logged(&request.password, None, Some(ip)) {
        return Err(AppError::BadRequest(rule.message()));
    }

    // Resolve the requested membership_type slug to an FK. Unknown
    // slugs fail loudly (BadRequest) — silently mapping to a default
    // would mask client typos.
    let membership_type_id = match request.membership_type_slug.as_deref() {
        Some(slug) => {
            let mt = membership_type_service
                .get_by_slug(slug)
                .await?
                .ok_or_else(|| {
                    AppError::BadRequest(format!("Unknown membership type slug: {}", slug,))
                })?;
            // A deactivated type is not signup-able. Reject it with the
            // same 400 AND the same message as an unknown slug, before any
            // member is created — inactive types are excluded from the public
            // listing, and using an identical message keeps a prober from
            // distinguishing "never existed" from "exists but deactivated".
            if !mt.is_active {
                return Err(AppError::BadRequest(format!(
                    "Unknown membership type slug: {}",
                    slug,
                )));
            }
            Some(mt.id)
        }
        None => None,
    };

    // Everything above answers the same for any email. From here the
    // request is shaped so the registered and the unregistered address
    // also look alike: both lookups run for both, each path then does
    // exactly one Argon2 operation (hashing the new password, or
    // checking it against the existing account, or a dummy), every
    // email goes out on the background worker, and the username is
    // judged by one rule. A taken username answers 409 whatever the
    // email — if it did not, the status would say which emails exist to
    // anyone holding a username they know is taken.
    let retry = RetryContext {
        member_repo: member_repo.as_ref(),
        member_service: &member_service,
        payment_repo: payment_repo.as_ref(),
        membership_type_service: &membership_type_service,
        stripe_client: stripe_client.as_deref(),
        settings_service: &settings_service,
        settings: &settings,
        db_pool: &db_pool,
        login_limiter: &login_limiter.0,
        signup_mode,
        ip,
    };

    if let Some(account) = member_repo.find_by_email(email).await? {
        return answer_existing_account(&retry, &account, email, username, &request.password).await;
    }

    let held_for_another = member_repo
        .username_held_for(username)
        .await?
        .is_some_and(|held| !held.eq_ignore_ascii_case(email));
    if held_for_another || member_repo.find_by_username(username).await?.is_some() {
        AuthService::verify_dummy(&request.password).await;
        retry.spend_failure(email);
        return Err(username_taken());
    }

    let create_request = CreateMemberRequest {
        email: email.to_string(),
        username: username.to_string(),
        full_name: full_name.to_string(),
        password: request.password.clone(),
        membership_type_id,
        ..Default::default()
    };
    let member = match member_repo.create(create_request).await {
        Ok(member) => member,
        Err(e) => {
            let is_unique_violation = matches!(
                &e,
                AppError::Database(sqlx::Error::Database(db_err)) if db_err.is_unique_violation()
            );
            if !is_unique_violation {
                return Err(e);
            }
            // Another request took the email or the username between
            // the lookups and the insert.
            return match member_repo.find_by_email(email).await? {
                Some(account) => {
                    answer_existing_account(&retry, &account, email, username, &request.password)
                        .await
                }
                None => {
                    retry.spend_failure(email);
                    Err(username_taken())
                }
            };
        }
    };

    // Signup does not reach Stripe: a payment-mode signup creates the
    // Pending member and queues the verification email, but the Stripe
    // customer + Checkout session are deferred until the member verifies
    // their email (see `initiate_checkout_on_verify`, called from the
    // verify handler). Gating the Stripe surface behind a verifiable
    // inbox is what stops automated card-testing signups from ever
    // reaching checkout.
    member_service.queue_verification_email(&member);
    Ok(accepted(signup_mode))
}

/// What the existing-account path needs, bundled so the two places that
/// reach it (the lookup, and the insert that lost a race) call it alike.
struct RetryContext<'a> {
    member_repo: &'a dyn MemberRepository,
    member_service: &'a MemberService,
    payment_repo: &'a dyn PaymentRepository,
    membership_type_service: &'a MembershipTypeService,
    stripe_client: Option<&'a StripeClient>,
    settings_service: &'a SettingsService,
    settings: &'a Settings,
    db_pool: &'a SqlitePool,
    login_limiter: &'a CredentialLimiter,
    signup_mode: SignupMode,
    ip: std::net::IpAddr,
}

impl RetryContext<'_> {
    /// In payment mode a signup naming an existing account is a password
    /// check (the retry), so one that does not verify spends that
    /// account's login failure budget, like a failed login. Spent for an
    /// address with no account too, so the budget cannot say which
    /// addresses have one. Approval mode checks no password and spends
    /// nothing.
    fn spend_failure(&self, email: &str) {
        if self.signup_mode == SignupMode::Payment {
            self.login_limiter.record_failure(self.ip, email);
        }
    }
}

/// An account that somebody other than a passer-by has stood behind:
/// its email was verified, or it has left `Pending`. Anyone can create
/// the other kind for any address, by signing up.
fn is_established(account: &Member) -> bool {
    account.email_verified() || account.status != MemberStatus::Pending
}

/// Answer a signup whose email already has an account, as a new signup
/// would be answered.
///
/// The one caller told anything different is the account's owner in
/// payment mode: Pending, email verified, password correct. They get
/// their checkout back (200). Everyone else gets [`accepted`], or the
/// same 409 a new email with that username would get, and the account's
/// address gets the notice.
async fn answer_existing_account(
    ctx: &RetryContext<'_>,
    account: &Member,
    email: &str,
    username: &str,
    password: &str,
) -> Result<SignupAnswer> {
    // The retry checks a password, so it draws on the same per-account
    // failure budget as login. Out of budget it is not attempted, and
    // the Argon2 work a new signup would have done is done anyway.
    let retry = if ctx.signup_mode == SignupMode::Payment
        && ctx
            .login_limiter
            .check(ctx.ip, email, "public.signup_retry")
    {
        retry_pending_checkout(ctx, account, email, password).await?
    } else {
        AuthService::verify_dummy(password).await;
        Retry::NotOwner
    };

    match retry {
        Retry::Checkout(url) => {
            return Ok((
                StatusCode::OK,
                Json(SignupResponse {
                    status: account.status,
                    message: "Welcome back — complete your membership payment at the checkout \
                              link."
                        .to_string(),
                    checkout_url: Some(url),
                }),
            ));
        }
        // The owner of a signup that was never verified: send the link
        // again, which is what a new signup gets.
        Retry::Unverified => ctx.member_service.queue_verification_email(account),
        Retry::NotOwner => ctx.member_service.notify_signup_attempt(account),
    }

    // The account's own username does not count against it while the
    // account is one anybody could have made: a signup submitted twice
    // must answer the second time as it did the first, whether or not
    // the first created the account.
    let holder = ctx.member_repo.find_by_username(username).await?;
    if holder
        .as_ref()
        .is_some_and(|holder| holder.id != account.id || is_established(account))
    {
        return Err(username_taken());
    }
    // A new email would have taken this username by creating an account.
    // Nothing is created here, so the username is held instead: the next
    // signup asking for it is refused either way, and so cannot tell
    // which of the two happened.
    let held_for_another = ctx
        .member_repo
        .username_held_for(username)
        .await?
        .is_some_and(|held| !held.eq_ignore_ascii_case(&account.email));
    if held_for_another {
        return Err(username_taken());
    }
    if holder.is_none() {
        ctx.member_repo
            .hold_username(username, &account.email)
            .await?;
    }
    Ok(accepted(ctx.signup_mode))
}

/// Success/cancel URLs for a signup checkout: the operator-set
/// `stripe.success_url` / `stripe.cancel_url` settings when they are full
/// URLs (point these at the marketing site's welcome/cancel pages), else
/// the portal payment pages. Stripe refuses the whole session over a
/// return address that is not a full URL, so a stored value that is not
/// one is passed over rather than sent.
async fn signup_checkout_urls(
    settings_service: &SettingsService,
    settings: &Settings,
) -> (String, String) {
    let usable = |v: crate::error::Result<String>| {
        v.ok()
            .map(|s| s.trim().to_string())
            .filter(|s| crate::service::settings_service::is_checkout_return_url(s))
    };
    let success = usable(settings_service.get_value(stripe_keys::SUCCESS_URL).await)
        .unwrap_or_else(|| format!("{}/portal/payments/success", settings.server.base_url));
    let cancel = usable(settings_service.get_value(stripe_keys::CANCEL_URL).await)
        .unwrap_or_else(|| format!("{}/portal/payments/cancel", settings.server.base_url));
    (success, cancel)
}

/// Create the Stripe Checkout session for a signup (fresh or retried).
/// Reuses the portal dues-checkout contract — the session metadata
/// (`member_id`, `payment_type=membership`, `membership_type_slug`) is
/// exactly what the webhook path already honors to record the payment,
/// extend dues, and activate the member.
///
/// When `membership.signup_auto_renew` is on (the default), the session
/// is bound to a Stripe customer for the member with the card saved
/// off-session and `save_card=true` metadata — the completed-checkout
/// webhook keys auto-renew enrollment on that stamp.
async fn create_signup_checkout(
    stripe_client: &StripeClient,
    settings_service: &SettingsService,
    settings: &Settings,
    member: &crate::domain::Member,
    membership_type: &MembershipTypeConfig,
) -> Result<String> {
    let save_card = settings_service.signup_auto_renew().await;
    let customer_id = if save_card {
        // Soft-fail to a one-off session: a customer-creation hiccup
        // must not block the signup payment itself.
        match stripe_client
            .get_or_create_customer(member.id, &member.email, &member.full_name)
            .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::error!(
                    "Signup auto-renew: customer creation failed for member {} \
                     (falling back to one-off checkout): {}",
                    member.id,
                    e,
                );
                None
            }
        }
    } else {
        None
    };
    let save_card = save_card && customer_id.is_some();

    let (success_url, cancel_url) = signup_checkout_urls(settings_service, settings).await;
    let (url, _payment_id) = stripe_client
        .create_membership_checkout_session(
            member.id,
            &membership_type.name,
            &membership_type.slug,
            membership_type.fee_cents as i64,
            success_url,
            cancel_url,
            customer_id,
            save_card,
        )
        .await?;
    Ok(url)
}

/// The membership type a signup still owes its first payment for: payment
/// mode, member still `Pending`, no completed membership payment, and a
/// type with a fee. `None` when the member is in the approval funnel
/// instead.
async fn unpaid_signup_type(
    payment_repo: &dyn PaymentRepository,
    membership_type_service: &MembershipTypeService,
    settings_service: &SettingsService,
    member: &crate::domain::Member,
) -> Result<Option<MembershipTypeConfig>> {
    if settings_service.signup_mode().await != SignupMode::Payment {
        return Ok(None);
    }
    if member.status != MemberStatus::Pending {
        return Ok(None);
    }
    let payments = payment_repo.find_by_member(member.id).await?;
    let has_completed_membership_payment = payments.iter().any(|p| {
        matches!(p.kind, crate::domain::PaymentKind::Membership)
            && p.status == PaymentStatus::Completed
    });
    if has_completed_membership_payment {
        return Ok(None);
    }
    Ok(membership_type_service
        .get(member.membership_type_id)
        .await?
        .filter(|membership_type| membership_type.fee_cents > 0))
}

/// What a `Pending` member who has just proved their password is told at
/// sign-in. Only the owner sees this, so it can say what is missing.
pub(crate) async fn pending_sign_in_message(
    payment_repo: &dyn PaymentRepository,
    membership_type_service: &MembershipTypeService,
    settings_service: &SettingsService,
    member: &crate::domain::Member,
) -> &'static str {
    const AWAITING_APPROVAL: &str = "Your account is awaiting admin approval.";
    let owes_payment = unpaid_signup_type(
        payment_repo,
        membership_type_service,
        settings_service,
        member,
    )
    .await;
    match owes_payment {
        Ok(Some(_)) if !member.email_verified() => {
            "Your email address hasn't been verified yet. Open the link we emailed you, \
             or submit the join form again to be sent a new one."
        }
        Ok(Some(_)) => {
            "Your membership isn't active yet because payment hasn't been completed. \
             Submit the join form again with the same email and password to continue to payment."
        }
        Ok(None) | Err(_) => AWAITING_APPROVAL,
    }
}

/// Initiate a signup checkout at email-verification time, when the funnel
/// requires it. The verify handler calls this AFTER marking the email
/// verified, so the "a Stripe Checkout session is only ever created for a
/// verified member" invariant holds at this single call site.
///
/// Returns `Ok(Some(url))` when a Stripe Checkout session was created —
/// payment mode, member still `Pending`, no completed membership payment,
/// a paid membership type, and Stripe configured. Returns `Ok(None)` when
/// the member stays in the approval funnel (approval mode, a fee-0 type,
/// an already-paid member, or Stripe not configured); the caller then keeps
/// the "verified; awaiting review" result. Uses the same
/// `create_signup_checkout` contract (metadata + `signup_auto_renew`) as
/// every other signup checkout.
pub(crate) async fn initiate_checkout_on_verify(
    payment_repo: &dyn PaymentRepository,
    membership_type_service: &MembershipTypeService,
    stripe_client: Option<&StripeClient>,
    settings_service: &SettingsService,
    settings: &Settings,
    member: &crate::domain::Member,
) -> Result<Option<String>> {
    let Some(membership_type) = unpaid_signup_type(
        payment_repo,
        membership_type_service,
        settings_service,
        member,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(stripe_client) = stripe_client else {
        tracing::error!(
            "signup_mode=payment but Stripe is not configured; member {} verified \
             without a checkout session",
            member.id,
        );
        return Ok(None);
    };
    let url = create_signup_checkout(
        stripe_client,
        settings_service,
        settings,
        member,
        &membership_type,
    )
    .await?;
    Ok(Some(url))
}

/// What the payment-mode retry made of the caller.
enum Retry {
    /// The owner, verified and still unpaid: resume at this Checkout URL.
    Checkout(String),
    /// The owner (the password verified), but the email was never
    /// verified. No checkout — the retry must not become an unverified
    /// back door to Stripe. A bot sets, and so knows, its own password.
    Unverified,
    /// Anyone else, and an owner there is no checkout for.
    NotOwner,
}

/// The payment-mode duplicate-signup retry (see the pay-at-signup
/// spec): [`Retry::Checkout`] only when ALL of these hold — `account` is
/// a Pending member with no completed membership payment, the supplied
/// password verifies against its hash, its email is verified, Stripe is
/// configured, and its membership type has a fee.
///
/// Does exactly one Argon2 operation on every path. The caller has
/// already checked `login_limiter`; a password that does not verify is
/// recorded against it here.
async fn retry_pending_checkout(
    ctx: &RetryContext<'_>,
    account: &Member,
    email: &str,
    password: &str,
) -> Result<Retry> {
    // Every branch that does not verify the password spends the account's
    // failure budget, real hash or dummy alike: spending it only on a
    // real mismatch would make the budget itself say which emails belong
    // to a Pending member.
    if account.status != MemberStatus::Pending {
        AuthService::verify_dummy(password).await;
        ctx.spend_failure(email);
        return Ok(Retry::NotOwner);
    }
    let Some((_, hash)) = crate::auth::get_password_hash(ctx.db_pool, email).await? else {
        AuthService::verify_dummy(password).await;
        ctx.spend_failure(email);
        return Ok(Retry::NotOwner);
    };
    if !AuthService::verify_password(password, &hash)
        .await
        .unwrap_or(false)
    {
        ctx.spend_failure(email);
        return Ok(Retry::NotOwner);
    }
    let payments = ctx.payment_repo.find_by_member(account.id).await?;
    let has_completed_membership_payment = payments.iter().any(|p| {
        matches!(p.kind, crate::domain::PaymentKind::Membership)
            && p.status == PaymentStatus::Completed
    });
    if has_completed_membership_payment {
        return Ok(Retry::NotOwner);
    }
    if !account.email_verified() {
        return Ok(Retry::Unverified);
    }

    let Some(stripe_client) = ctx.stripe_client else {
        return Ok(Retry::NotOwner);
    };
    let Some(membership_type) = ctx
        .membership_type_service
        .get(account.membership_type_id)
        .await?
    else {
        return Ok(Retry::NotOwner);
    };
    if membership_type.fee_cents <= 0 {
        return Ok(Retry::NotOwner);
    }

    // Prefer resuming the existing OPEN session over minting another:
    // a retry must not accumulate duplicate pending payment rows or
    // leave several payable sessions open at once. `find_by_member` is
    // newest-first, so the first pending checkout row is the latest.
    // Any session found no-longer-open is superseded: its Pending row
    // flips to Failed so the ledger reads truthfully.
    let pending_sessions: Vec<(Uuid, String)> = payments
        .iter()
        .filter(|p| {
            p.status == PaymentStatus::Pending
                && matches!(p.kind, crate::domain::PaymentKind::Membership)
        })
        .filter_map(|p| match &p.external_id {
            Some(crate::domain::StripeRef::CheckoutSession(sid)) => Some((p.id, sid.clone())),
            _ => None,
        })
        .collect();
    for (payment_id, session_id) in &pending_sessions {
        match stripe_client
            .gateway()
            .retrieve_checkout_session(session_id)
            .await
        {
            Ok(session) if session.is_open => {
                if let Some(url) = session.url {
                    return Ok(Retry::Checkout(url));
                }
            }
            Ok(_) => {
                // Expired or completed-without-our-webhook-yet: mark the
                // stale pending row Failed before minting a replacement.
                let _ = ctx.payment_repo.fail_pending_payment(*payment_id).await;
            }
            Err(e) => {
                tracing::warn!(
                    "Signup retry: could not retrieve checkout session {} for member {}: {}",
                    session_id,
                    account.id,
                    e,
                );
            }
        }
    }

    let url = create_signup_checkout(
        stripe_client,
        ctx.settings_service,
        ctx.settings,
        account,
        &membership_type,
    )
    .await?;
    Ok(Retry::Checkout(url))
}
