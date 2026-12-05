//! `POST /api/payments/webhook/stripe` is unauthenticated, and a request
//! whose signature does not verify raises an admin alert. What one
//! caller can make that cost is bounded: the alert is throttled per
//! kind, delivered off the request, and repeated failures from one
//! address are refused.
//!
//! Run: cargo test --features test-utils --test webhook_rejection_alert_test

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use coterie::{
    api::state::AppState,
    domain::NotificationKind,
    error::Result as CoterieResult,
    integrations::{Integration, IntegrationEvent},
    payments::{fake_gateway::FakeStripeGateway, WebhookDispatcher},
};
use tokio::sync::Semaphore;
use tower::ServiceExt;

mod common;
use common::{build_app_state, fresh_pool, merged_router};

/// Records every alert it is handed, once `gate` lets it through.
struct GatedRecorder {
    alerts: Arc<Mutex<Vec<(NotificationKind, String, String)>>>,
    gate: Arc<Semaphore>,
}

#[async_trait]
impl Integration for GatedRecorder {
    fn name(&self) -> &str {
        "test-gated-recorder"
    }
    fn is_enabled(&self) -> bool {
        true
    }
    async fn health_check(&self) -> CoterieResult<()> {
        Ok(())
    }
    async fn handle_event(&self, event: &IntegrationEvent) -> CoterieResult<()> {
        let _permit = self.gate.acquire().await.expect("gate stays open");
        if let IntegrationEvent::AdminAlert {
            kind,
            subject,
            body,
        } = event
        {
            self.alerts
                .lock()
                .unwrap()
                .push((*kind, subject.clone(), body.clone()));
        }
        Ok(())
    }
}

struct Harness {
    state: AppState,
    app: Router,
    alerts: Arc<Mutex<Vec<(NotificationKind, String, String)>>>,
    gate: Arc<Semaphore>,
}

/// The merged app with Stripe configured (a dispatcher holding a known
/// webhook secret) and a recorder on the integration fan-out. `open`
/// decides whether the recorder delivers at once or waits for the gate.
async fn harness(open: bool) -> Harness {
    let state = build_app_state(fresh_pool().await).await;
    state
        .admin_exists_observed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let ctx = &state.service_context;

    let dispatcher = WebhookDispatcher::new(
        Arc::new(FakeStripeGateway::new()),
        "whsec_test_dummy".to_string(),
        ctx.payment_repo.clone(),
        ctx.member_repo.clone(),
        ctx.event_repo.clone(),
        ctx.series_enrollment_repo.clone(),
        ctx.processed_events_repo.clone(),
        ctx.membership_type_service.clone(),
        ctx.integration_manager.clone(),
        ctx.audit_service.clone(),
    );
    ctx.stripe_handle
        .install_for_test(None, Some(Arc::new(dispatcher)));

    let alerts = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(Semaphore::new(if open {
        Semaphore::MAX_PERMITS
    } else {
        0
    }));
    ctx.integration_manager
        .register(Arc::new(GatedRecorder {
            alerts: alerts.clone(),
            gate: gate.clone(),
        }))
        .await;

    Harness {
        app: merged_router(state.clone()),
        state,
        alerts,
        gate,
    }
}

impl Harness {
    async fn forged_webhook(&self) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri("/api/payments/webhook/stripe")
            .header("Stripe-Signature", "t=1,v1=00")
            .body(Body::from("{}"))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap().status()
    }

    async fn delivered(&self) -> Vec<(NotificationKind, String, String)> {
        self.state.service_context.integration_manager.flush().await;
        self.alerts.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_burst_of_forged_webhooks_raises_one_alert() {
    let h = harness(true).await;

    for _ in 0..5 {
        assert_eq!(h.forged_webhook().await, StatusCode::BAD_REQUEST);
    }

    let alerts = h.delivered().await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].0, NotificationKind::StripeWebhookRejected);
    assert_eq!(alerts[0].1, "Stripe webhook signature failed");
}

#[tokio::test]
async fn the_request_does_not_wait_for_the_alert_to_be_delivered() {
    let h = harness(false).await;

    let status = tokio::time::timeout(Duration::from_secs(10), h.forged_webhook())
        .await
        .expect("the response must not wait on alert delivery");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(h.alerts.lock().unwrap().is_empty());

    h.gate.add_permits(1);
    assert_eq!(h.delivered().await.len(), 1);
}

#[tokio::test]
async fn repeated_failures_from_one_address_are_refused() {
    let h = harness(true).await;

    for _ in 0..10 {
        assert_eq!(h.forged_webhook().await, StatusCode::BAD_REQUEST);
    }
    for _ in 0..3 {
        assert_eq!(h.forged_webhook().await, StatusCode::TOO_MANY_REQUESTS);
    }

    assert_eq!(h.delivered().await.len(), 1);
}
