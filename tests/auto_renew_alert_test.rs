//! Integration tests for `AutoRenew::process_scheduled_payment` — its
//! terminal-failure AdminAlert dispatch (a22), and whether it charges at
//! all when the coverage a queued renewal was scheduled against has been
//! refunded (a59).
//!
//! Hits a real in-memory SQLite + migrations + `BillingService` so the
//! actual production path executes end-to-end. The test
//! `RecordingIntegration` captures every `IntegrationEvent` so the
//! tests can assert which AdminAlerts fired (or didn't).
//!
//! Run with: cargo test --features test-utils --test auto_renew_alert_test

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use coterie::{
    api::state::{MoneyLimiter, RateLimiter},
    auth::SecretCrypto,
    domain::{
        CreateMemberRequest, Payer, Payment, PaymentKind, PaymentMethod, PaymentStatus, SavedCard,
        ScheduledPayment, ScheduledPaymentStatus,
    },
    email::{EmailMessage, EmailSender},
    error::{AppError, Result as CoterieResult},
    integrations::{Integration, IntegrationEvent, IntegrationManager},
    payments::{
        fake_gateway::{FakeCall, FakeStripeGateway},
        gateway::StripeGateway,
        StripeClient,
    },
    repository::{
        EventRepository, MemberRepository, PaymentRepository, SavedCardRepository,
        ScheduledPaymentRepository, SqliteEventRepository, SqliteMemberRepository,
        SqlitePaymentRepository, SqliteSavedCardRepository, SqliteScheduledPaymentRepository,
    },
    service::{
        billing_service::BillingService, membership_type_service::MembershipTypeService,
        payment_admin_service::PaymentAdminService, settings_service::SettingsService,
    },
};
use sqlx::SqlitePool;

mod common;
use common::fresh_pool;
use uuid::Uuid;

// ---------------------------------------------------------------------
// RecordingIntegration — test-only Integration impl that captures every
// dispatched IntegrationEvent into a shared Vec the test can inspect.
// Mirrors the shim in stripe_webhook_test.rs (a21). Co-located rather
// than extracted so the test file stays self-contained.
// ---------------------------------------------------------------------

struct RecordingIntegration {
    events: Arc<Mutex<Vec<IntegrationEvent>>>,
}

#[async_trait]
impl Integration for RecordingIntegration {
    fn name(&self) -> &str {
        "test-recording"
    }
    fn is_enabled(&self) -> bool {
        true
    }
    async fn health_check(&self) -> CoterieResult<()> {
        Ok(())
    }
    async fn handle_event(&self, event: &IntegrationEvent) -> CoterieResult<()> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

fn admin_alerts(events: &Arc<Mutex<Vec<IntegrationEvent>>>) -> Vec<(String, String)> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            IntegrationEvent::AdminAlert { subject, body, .. } => {
                Some((subject.clone(), body.clone()))
            }
            _ => None,
        })
        .collect()
}

struct NoopEmailSender;

#[async_trait]
impl EmailSender for NoopEmailSender {
    async fn send(&self, _message: &EmailMessage) -> CoterieResult<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

struct Harness {
    pool: SqlitePool,
    billing: BillingService,
    fake: Arc<FakeStripeGateway>,
    scheduled_repo: Arc<SqliteScheduledPaymentRepository>,
    saved_card_repo: Arc<SqliteSavedCardRepository>,
    payment_repo: Arc<dyn PaymentRepository>,
    payment_admin: PaymentAdminService,
    recorded_events: Arc<Mutex<Vec<IntegrationEvent>>>,
}

async fn build_harness() -> Harness {
    let pool = fresh_pool().await;
    let fake = Arc::new(FakeStripeGateway::new());

    let payment_repo: Arc<dyn PaymentRepository> =
        Arc::new(SqlitePaymentRepository::new(pool.clone()));
    let member_repo: Arc<dyn MemberRepository> =
        Arc::new(SqliteMemberRepository::new(pool.clone()));
    let event_repo: Arc<dyn EventRepository> = Arc::new(SqliteEventRepository::new(pool.clone()));
    let scheduled_repo = Arc::new(SqliteScheduledPaymentRepository::new(pool.clone()));
    let saved_card_repo = Arc::new(SqliteSavedCardRepository::new(pool.clone()));
    let mt_repo = Arc::new(coterie::repository::SqliteMembershipTypeRepository::new(
        pool.clone(),
    ));
    let mt_service = Arc::new(MembershipTypeService::new(mt_repo));
    let crypto = Arc::new(SecretCrypto::new("test-secret-please-ignore"));
    let settings = Arc::new(SettingsService::new(pool.clone(), crypto));
    let email: Arc<dyn EmailSender> = Arc::new(NoopEmailSender);

    let integrations = Arc::new(IntegrationManager::new());
    let recorded_events: Arc<Mutex<Vec<IntegrationEvent>>> = Arc::new(Mutex::new(Vec::new()));
    integrations
        .register(Arc::new(RecordingIntegration {
            events: recorded_events.clone(),
        }))
        .await;

    let gw: Arc<dyn StripeGateway> = fake.clone();
    let stripe_client = Arc::new(StripeClient::with_gateway(
        gw,
        payment_repo.clone(),
        member_repo.clone(),
    ));

    // The admin refund route, so the refund→renewal tests below drive
    // the real operator action rather than poking the repository.
    let payment_admin = PaymentAdminService::new(
        payment_repo.clone(),
        event_repo.clone(),
        Arc::new(coterie::repository::SqliteSeriesEnrollmentRepository::new(
            pool.clone(),
        )),
        Arc::new(coterie::payments::StripeHandle::preloaded(None, None)),
        Arc::new(coterie::service::audit_service::AuditService::new(
            pool.clone(),
        )),
        integrations.clone(),
        MoneyLimiter(RateLimiter::new(1000, std::time::Duration::from_secs(60))),
    );

    let billing = BillingService::new(
        scheduled_repo.clone() as Arc<dyn ScheduledPaymentRepository>,
        payment_repo.clone(),
        saved_card_repo.clone() as Arc<dyn SavedCardRepository>,
        member_repo,
        event_repo,
        mt_service,
        settings,
        email,
        integrations,
        Arc::new(coterie::payments::StripeHandle::preloaded(
            Some(stripe_client),
            None,
        )),
        "http://localhost:3000".to_string(),
        pool.clone(),
    );

    Harness {
        pool,
        billing,
        fake,
        scheduled_repo,
        saved_card_repo,
        payment_repo,
        payment_admin,
        recorded_events,
    }
}

// ---------------------------------------------------------------------
// Seed helpers
// ---------------------------------------------------------------------

/// Insert an Active coterie_managed member with the seeded 'member'
/// membership type, a stripe_customer_id (so charge_saved_card can find
/// it), and a relative `dues_paid_until` 30 days out (per a14/a15 anchor
/// rule).
async fn seed_coterie_managed_member(pool: &SqlitePool) -> (Uuid, Uuid) {
    let repo = SqliteMemberRepository::new(pool.clone());
    let member = repo
        .create(CreateMemberRequest {
            email: format!("m-{}@example.com", Uuid::new_v4()),
            username: format!("u_{}", Uuid::new_v4().simple()),
            full_name: "Jane Smith".to_string(),
            password: "p4ssword_long_enough".to_string(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create member");

    let mt_id: String =
        sqlx::query_scalar("SELECT id FROM membership_types WHERE slug = 'member' LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("seeded 'member' membership_type");
    let mt_uuid = Uuid::parse_str(&mt_id).expect("mt uuid");

    let dues_until = Utc::now() + Duration::days(30);

    sqlx::query(
        "UPDATE members \
         SET stripe_customer_id = ?, billing_mode = 'coterie_managed', \
             membership_type_id = ?, dues_paid_until = ?, status = 'Active' \
         WHERE id = ?",
    )
    .bind(format!("cus_test_{}", member.id))
    .bind(&mt_id)
    .bind(dues_until)
    .bind(member.id.to_string())
    .execute(pool)
    .await
    .expect("stamp coterie_managed + customer + dues");

    (member.id, mt_uuid)
}

/// Insert a default SavedCard that won't expire within the test window.
async fn seed_default_card(saved_card_repo: &Arc<SqliteSavedCardRepository>, member_id: Uuid) {
    use chrono::Datelike;
    let now = Utc::now();
    let card = SavedCard {
        id: Uuid::new_v4(),
        member_id,
        stripe_payment_method_id: format!("pm_test_{}", Uuid::new_v4()),
        card_last_four: "4242".to_string(),
        card_brand: "visa".to_string(),
        exp_month: 12,
        exp_year: now.year() + 5,
        is_default: true,
        fingerprint: None,
        created_at: now,
        updated_at: now,
    };
    saved_card_repo.create(card).await.expect("create card");
}

/// Insert a Pending scheduled_payment row with the requested retry_count.
async fn seed_scheduled_payment(
    scheduled_repo: &Arc<SqliteScheduledPaymentRepository>,
    member_id: Uuid,
    membership_type_id: Uuid,
    retry_count: i32,
) -> Uuid {
    let now = Utc::now();
    let sp = ScheduledPayment {
        id: Uuid::new_v4(),
        member_id,
        membership_type_id,
        amount_cents: 50_00,
        currency: "USD".to_string(),
        due_date: now.date_naive(),
        status: ScheduledPaymentStatus::Pending,
        retry_count,
        last_attempt_at: None,
        payment_id: None,
        failure_reason: None,
        created_at: now,
        updated_at: now,
    };
    let created = scheduled_repo
        .create(sp)
        .await
        .expect("create scheduled_payment");
    created.id
}

async fn scheduled_status(pool: &SqlitePool, id: Uuid) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM scheduled_payments WHERE id = ?")
        .bind(id.to_string())
        .fetch_one(pool)
        .await
        .expect("query scheduled_payments status")
}

async fn payments_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM payments")
        .fetch_one(pool)
        .await
        .expect("count payments")
}

async fn member_dues_until(pool: &SqlitePool, member_id: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT dues_paid_until FROM members WHERE id = ?")
        .bind(member_id.to_string())
        .fetch_one(pool)
        .await
        .expect("query member dues_paid_until")
}

async fn member_billing_mode(pool: &SqlitePool, member_id: Uuid) -> String {
    sqlx::query_scalar::<_, String>("SELECT billing_mode FROM members WHERE id = ?")
        .bind(member_id.to_string())
        .fetch_one(pool)
        .await
        .expect("query member billing_mode")
}

/// Insert a member on `stripe_subscription` with a customer + subscription
/// id set, so `disable_auto_renew` takes the Stripe-cancel branch.
async fn seed_stripe_subscription_member(pool: &SqlitePool) -> Uuid {
    let repo = SqliteMemberRepository::new(pool.clone());
    let member = repo
        .create(CreateMemberRequest {
            email: format!("s-{}@example.com", Uuid::new_v4()),
            username: format!("s_{}", Uuid::new_v4().simple()),
            full_name: "Sub Scriber".to_string(),
            password: "p4ssword_long_enough".to_string(),
            membership_type_id: None,
            ..Default::default()
        })
        .await
        .expect("create member");

    sqlx::query(
        "UPDATE members \
         SET stripe_customer_id = ?, stripe_subscription_id = ?, \
             billing_mode = 'stripe_subscription' \
         WHERE id = ?",
    )
    .bind(format!("cus_test_{}", member.id))
    .bind(format!("sub_test_{}", member.id))
    .bind(member.id.to_string())
    .execute(pool)
    .await
    .expect("stamp stripe_subscription + customer + subscription id");

    member.id
}

/// Put a member one billing period into a paid membership: a Completed
/// membership payment that extended their dues, plus the renewal that
/// extension queued, both wound forward to the day the coverage runs
/// out — the day the runner charges. There is no clock to advance in a
/// test, so the two dates move instead of "now".
///
/// Returns (member_id, payment_id, scheduled_payment_id).
async fn seed_paid_member_due_for_renewal(h: &Harness) -> (Uuid, Uuid, Uuid) {
    let (member_id, mt_id) = seed_coterie_managed_member(&h.pool).await;
    seed_default_card(&h.saved_card_repo, member_id).await;

    let now = Utc::now();
    let payment = h
        .payment_repo
        .create(Payment {
            id: Uuid::new_v4(),
            payer: Payer::Member(member_id),
            amount_cents: 500,
            currency: "USD".to_string(),
            status: PaymentStatus::Completed,
            payment_method: PaymentMethod::Manual,
            kind: PaymentKind::Membership,
            external_id: None,
            description: "Membership dues".to_string(),
            paid_at: Some(now),
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("create membership payment");

    h.billing
        .auto_renew
        .extend_member_dues(payment.id, member_id, mt_id)
        .await
        .expect("extend dues");
    h.billing
        .auto_renew
        .reschedule_after_payment(member_id, "member")
        .await
        .expect("queue the renewal this payment earns");

    sqlx::query("UPDATE members SET dues_paid_until = ? WHERE id = ?")
        .bind(now)
        .bind(member_id.to_string())
        .execute(&h.pool)
        .await
        .expect("wind the dues window to its last day");
    sqlx::query("UPDATE scheduled_payments SET due_date = ? WHERE member_id = ?")
        .bind(now.date_naive())
        .bind(member_id.to_string())
        .execute(&h.pool)
        .await
        .expect("wind the queued renewal to today");

    let scheduled_id: String =
        sqlx::query_scalar("SELECT id FROM scheduled_payments WHERE member_id = ?")
            .bind(member_id.to_string())
            .fetch_one(&h.pool)
            .await
            .expect("the queued renewal");

    (
        member_id,
        payment.id,
        Uuid::parse_str(&scheduled_id).expect("scheduled uuid"),
    )
}

fn charged_the_card(fake: &Arc<FakeStripeGateway>) -> bool {
    fake.calls()
        .iter()
        .any(|c| matches!(c, FakeCall::CreatePaymentIntent(_)))
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

/// Control for the test below: the same member, unrefunded, IS charged
/// on the day their coverage ends. Without this, "no renewal charge"
/// could pass for any reason at all.
#[tokio::test]
async fn a_member_whose_coverage_ends_today_is_renewed() {
    let h = build_harness().await;
    let (_member_id, _payment_id, scheduled_id) = seed_paid_member_due_for_renewal(&h).await;
    assert_eq!(
        payments_count(&h.pool).await,
        1,
        "just the original payment"
    );

    h.billing
        .auto_renew
        .run_billing_cycle()
        .await
        .expect("billing cycle");

    assert_eq!(scheduled_status(&h.pool, scheduled_id).await, "completed");
    assert_eq!(payments_count(&h.pool).await, 2, "the renewal charged");
    assert!(charged_the_card(&h.fake), "the saved card was charged");
}

/// The production symptom, end to end: a member charged for a month and
/// then refunded was still charged a renewal when that (already
/// returned) month would have ended. The refund now retracts the dues
/// the payment granted, and the renewal queued against that coverage
/// stops rather than billing for a period nobody holds.
#[tokio::test]
async fn a_refunded_membership_payment_does_not_renew() {
    let h = build_harness().await;
    let (member_id, payment_id, scheduled_id) = seed_paid_member_due_for_renewal(&h).await;

    h.payment_admin
        .refund(member_id, payment_id, "127.0.0.1".parse().unwrap())
        .await
        .expect("admin refund");

    let dues_after_refund = member_dues_until(&h.pool, member_id).await;
    assert!(
        dues_after_refund.is_some(),
        "the window is reduced, not cleared",
    );

    h.billing
        .auto_renew
        .run_billing_cycle()
        .await
        .expect("billing cycle");

    assert_eq!(
        scheduled_status(&h.pool, scheduled_id).await,
        "cancelled",
        "the renewal was queued against coverage that got refunded",
    );
    assert_eq!(
        payments_count(&h.pool).await,
        1,
        "no renewal payment row — a refund must not produce a charge",
    );
    assert!(
        !charged_the_card(&h.fake),
        "the member's card was never touched",
    );
}

async fn set_member_status(pool: &SqlitePool, member_id: Uuid, status: &str) {
    sqlx::query("UPDATE members SET status = ? WHERE id = ?")
        .bind(status)
        .bind(member_id.to_string())
        .execute(pool)
        .await
        .expect("set member status");
}

async fn scheduled_failure_reason(pool: &SqlitePool, id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT failure_reason FROM scheduled_payments WHERE id = ?")
        .bind(id.to_string())
        .fetch_one(pool)
        .await
        .expect("query scheduled_payments failure_reason")
}

/// (old_value, new_value) of each audit row recording a renewal the
/// runner cancelled for this member.
async fn cancelled_renewal_audits(pool: &SqlitePool, member_id: Uuid) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT old_value, new_value FROM audit_logs \
         WHERE action = 'cancel_scheduled_renewal' AND entity_type = 'member' AND entity_id = ?",
    )
    .bind(member_id.to_string())
    .fetch_all(pool)
    .await
    .expect("query audit_logs")
}

/// A member an admin has suspended, or whose account was never approved
/// or paid for, is not charged a renewal. The renewal is cancelled, so
/// later cycles leave it alone, and an audit row records why.
#[tokio::test]
async fn a_suspended_or_pending_member_is_not_charged_a_renewal() {
    for status in ["Suspended", "Pending"] {
        let h = build_harness().await;
        let (member_id, _payment_id, scheduled_id) = seed_paid_member_due_for_renewal(&h).await;
        set_member_status(&h.pool, member_id, status).await;

        for cycle in 1..=2 {
            let (succeeded, due) = h
                .billing
                .auto_renew
                .run_billing_cycle()
                .await
                .expect("billing cycle");
            assert_eq!(succeeded, 0, "{status}, cycle {cycle}");
            assert_eq!(
                due,
                if cycle == 1 { 1 } else { 0 },
                "{status}: the renewal is not picked up again after cycle 1"
            );
        }

        assert!(!charged_the_card(&h.fake), "{status}: card untouched");
        assert_eq!(
            payments_count(&h.pool).await,
            1,
            "{status}: no renewal payment row"
        );
        assert_eq!(scheduled_status(&h.pool, scheduled_id).await, "cancelled");
        assert_eq!(
            scheduled_failure_reason(&h.pool, scheduled_id).await,
            Some(format!("Member is {status} — not charged")),
        );

        let audits = cancelled_renewal_audits(&h.pool, member_id).await;
        assert_eq!(
            audits.len(),
            1,
            "{status}: one audit row, not one per cycle"
        );
        let (old_value, new_value) = &audits[0];
        assert!(old_value.contains(&scheduled_id.to_string()), "{old_value}");
        assert!(
            new_value.contains(&format!("member is {status}")),
            "{new_value}"
        );
        assert!(
            admin_alerts(&h.recorded_events).is_empty(),
            "{status}: not reported as a failed payment"
        );
    }
}

/// A lapsed member stays chargeable: paying is how dues are restored.
#[tokio::test]
async fn an_expired_member_is_still_charged_a_renewal() {
    let h = build_harness().await;
    let (member_id, _payment_id, scheduled_id) = seed_paid_member_due_for_renewal(&h).await;
    set_member_status(&h.pool, member_id, "Expired").await;

    h.billing
        .auto_renew
        .run_billing_cycle()
        .await
        .expect("billing cycle");

    assert_eq!(scheduled_status(&h.pool, scheduled_id).await, "completed");
    assert!(charged_the_card(&h.fake), "the saved card was charged");
    assert!(cancelled_renewal_audits(&h.pool, member_id)
        .await
        .is_empty());
}

#[tokio::test]
async fn terminal_failure_dispatches_admin_alert() {
    let h = build_harness().await;
    let (member_id, mt_id) = seed_coterie_managed_member(&h.pool).await;
    seed_default_card(&h.saved_card_repo, member_id).await;

    // billing.max_retry_attempts defaults to 3 (migration 004), so a
    // row at retry_count = 2 tips terminal on the next failure
    // (2 + 1 >= 3).
    let scheduled_id = seed_scheduled_payment(&h.scheduled_repo, member_id, mt_id, 2).await;

    // Force the gateway to fail this charge.
    h.fake
        .next_payment_intent_err(AppError::External("card_declined".to_string()));

    h.billing
        .auto_renew
        .process_scheduled_payment(scheduled_id)
        .await
        .expect("process_scheduled_payment returns Ok even on terminal failure");

    assert_eq!(
        scheduled_status(&h.pool, scheduled_id).await,
        "failed",
        "row must transition to Failed on terminal retry"
    );

    let alerts = admin_alerts(&h.recorded_events);
    assert!(
        !alerts.is_empty(),
        "expected at least one AdminAlert on terminal failure, got none"
    );
    let terminal = alerts
        .iter()
        .find(|(s, _)| s.contains("Coterie-managed renewal failed (final)"))
        .expect("alert subject must contain 'Coterie-managed renewal failed (final)'");
    assert!(
        terminal.0.contains("Jane Smith"),
        "subject must include member name, got: {:?}",
        terminal.0,
    );
    assert!(
        terminal.1.contains("Jane Smith"),
        "body must include member name, got: {:?}",
        terminal.1,
    );
    assert!(
        terminal.1.contains("$50.00"),
        "body must include amount $50.00, got: {:?}",
        terminal.1,
    );
    assert!(
        terminal.1.contains("3 / 3"),
        "body must include retry count '3 / 3', got: {:?}",
        terminal.1,
    );
    assert!(
        terminal.1.contains("card_declined"),
        "body must include the last failure reason, got: {:?}",
        terminal.1,
    );
    assert!(
        terminal
            .1
            .contains(&format!("/portal/admin/members/{}", member_id)),
        "body must include the member-detail portal link, got: {:?}",
        terminal.1,
    );
}

#[tokio::test]
async fn transient_failure_does_not_dispatch_admin_alert() {
    let h = build_harness().await;
    let (member_id, mt_id) = seed_coterie_managed_member(&h.pool).await;
    seed_default_card(&h.saved_card_repo, member_id).await;

    // retry_count = 0; with max_retries = 3, a single failure here
    // increments to 1 and bounces the row back to Pending. No alert.
    let scheduled_id = seed_scheduled_payment(&h.scheduled_repo, member_id, mt_id, 0).await;

    h.fake
        .next_payment_intent_err(AppError::External("card_declined".to_string()));

    h.billing
        .auto_renew
        .process_scheduled_payment(scheduled_id)
        .await
        .expect("process_scheduled_payment returns Ok on transient failure");

    assert_eq!(
        scheduled_status(&h.pool, scheduled_id).await,
        "pending",
        "row must return to Pending for retry on a non-terminal failure"
    );

    let alerts = admin_alerts(&h.recorded_events);
    assert!(
        alerts.is_empty(),
        "no AdminAlert should be dispatched on a transient retry; got {:?}",
        alerts,
    );
}

/// A worker whose atomic claim is lost (the row is already `processing`,
/// claimed by a racer) must short-circuit: no charge, no `payments` row,
/// no dues extension — and it returns `Ok(())` rather than erroring.
#[tokio::test]
async fn process_scheduled_payment_noops_when_claim_lost() {
    let h = build_harness().await;
    let (member_id, mt_id) = seed_coterie_managed_member(&h.pool).await;
    seed_default_card(&h.saved_card_repo, member_id).await;

    let scheduled_id = seed_scheduled_payment(&h.scheduled_repo, member_id, mt_id, 0).await;

    // Simulate a racer that already claimed this payment: force the row
    // to `processing` so our caller's guarded claim affects zero rows.
    sqlx::query("UPDATE scheduled_payments SET status = 'processing' WHERE id = ?")
        .bind(scheduled_id.to_string())
        .execute(&h.pool)
        .await
        .expect("pre-set status to processing");

    let payments_before = payments_count(&h.pool).await;
    let dues_before = member_dues_until(&h.pool, member_id).await;

    h.billing
        .auto_renew
        .process_scheduled_payment(scheduled_id)
        .await
        .expect("lost-claim path returns Ok(())");

    // No charge fired, so the fake gateway minted nothing and no
    // `payments` row exists.
    assert_eq!(
        payments_count(&h.pool).await,
        payments_before,
        "lost claim must not create a payments row"
    );

    // Dues unchanged — the per-payment_id idempotency of dues extension
    // never ran because we never reached the charge.
    assert_eq!(
        member_dues_until(&h.pool, member_id).await,
        dues_before,
        "lost claim must not extend the member's dues"
    );

    // The row stays exactly as the racer left it.
    assert_eq!(
        scheduled_status(&h.pool, scheduled_id).await,
        "processing",
        "lost claim must not alter the scheduled-payment status"
    );

    // And it must not be a charge masquerading as a no-op: no AdminAlert
    // (those only fire on the winner's success/terminal-failure paths).
    let alerts = admin_alerts(&h.recorded_events);
    assert!(
        alerts.is_empty(),
        "lost claim must not dispatch any AdminAlert; got {:?}",
        alerts,
    );
}

// ---------------------------------------------------------------------
// resilient-stripe-cancel: a cancel Stripe accepts but whose response is
// unparseable must be treated as success (no false failure, no rollback),
// while a genuine API error must still surface and roll back.
// ---------------------------------------------------------------------

#[tokio::test]
async fn disable_auto_renew_tolerates_unparseable_cancel_response() {
    let h = build_harness().await;
    let member_id = seed_stripe_subscription_member(&h.pool).await;

    // Stripe accepted the DELETE but the returned object couldn't be
    // deserialized — the resilient gateway reports success.
    h.fake.next_delete_subscription_parse_error();

    h.billing
        .auto_renew
        .disable_auto_renew(member_id)
        .await
        .expect("a parse-tolerated cancel must succeed, not surface an error");

    // No rollback: the member stays on 'manual', agreeing with the state
    // the customer.subscription.deleted webhook would set.
    assert_eq!(
        member_billing_mode(&h.pool, member_id).await,
        "manual",
        "billing mode must stay 'manual' — no rollback on a tolerated parse error",
    );

    // The cancel was actually attempted (not skipped).
    assert_eq!(
        h.fake
            .count_where(|c| matches!(c, FakeCall::DeleteSubscription { .. })),
        1,
        "delete_subscription should have been called exactly once",
    );
}

#[tokio::test]
async fn disable_auto_renew_still_fails_on_genuine_cancel_error() {
    let h = build_harness().await;
    let member_id = seed_stripe_subscription_member(&h.pool).await;

    // A real Stripe API error (e.g. subscription doesn't exist) must NOT
    // be tolerated — the tolerance is scoped to response-parse errors.
    h.fake
        .next_delete_subscription_err(AppError::External("No such subscription".to_string()));

    let err = h
        .billing
        .auto_renew
        .disable_auto_renew(member_id)
        .await
        .expect_err("a genuine Stripe API error must surface as a failure");
    assert!(matches!(err, AppError::External(_)), "got {:?}", err);

    // Rolled back so Stripe isn't left billing a 'manual' member.
    assert_eq!(
        member_billing_mode(&h.pool, member_id).await,
        "stripe_subscription",
        "a real cancel failure must roll the member back to 'stripe_subscription'",
    );
}
