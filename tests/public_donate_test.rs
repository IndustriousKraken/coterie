//! `POST /public/donate` records every donation against the donor
//! identity the caller typed, never against a member account.
//!
//! Run with: cargo test --features test-utils --test public_donate_test

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use coterie::{
    payments::{
        fake_gateway::FakeStripeGateway, gateway::StripeGateway, StripeClient, StripeHandle,
    },
    repository::{
        MemberRepository, PaymentRepository, SqliteMemberRepository, SqlitePaymentRepository,
    },
};
use sqlx::SqlitePool;
use tower::ServiceExt;

mod common;
use common::{build_app_state_full, fresh_pool, make_member, make_member_with_email};

async fn build(pool: &SqlitePool) -> Router {
    let admin = make_member(pool).await;
    sqlx::query("UPDATE members SET is_admin = 1 WHERE id = ?")
        .bind(admin.to_string())
        .execute(pool)
        .await
        .unwrap();

    let payment_repo: Arc<dyn PaymentRepository> =
        Arc::new(SqlitePaymentRepository::new(pool.clone()));
    let member_repo: Arc<dyn MemberRepository> =
        Arc::new(SqliteMemberRepository::new(pool.clone()));
    let gw: Arc<dyn StripeGateway> = Arc::new(FakeStripeGateway::new());
    let client = Arc::new(StripeClient::with_gateway(gw, payment_repo, member_repo));
    let handle = Arc::new(StripeHandle::preloaded(Some(client), None));

    let state = build_app_state_full(pool.clone(), Some(handle), None, None).await;

    coterie::api::create_app(state.clone())
        .merge(coterie::web::create_web_routes(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            coterie::api::middleware::setup::require_setup,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state,
            coterie::api::middleware::security::csrf_protect_unless_exempt,
        ))
}

#[tokio::test]
async fn a_donation_under_a_members_email_is_not_attached_to_the_member() {
    let pool = fresh_pool().await;
    let app = build(&pool).await;
    let (member_id, member_email) = make_member_with_email(&pool).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/public/donate")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "amount_cents": 2500,
                        "email": member_email,
                        "name": "Somebody Else",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let rows: Vec<(Option<String>, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT member_id, donor_name, donor_email FROM payments")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![(
            None,
            Some("Somebody Else".to_string()),
            Some(member_email.clone()),
        )],
        "the donation is a public donor's, whatever address was typed",
    );

    let members_payments = SqlitePaymentRepository::new(pool.clone())
        .find_by_member(member_id)
        .await
        .unwrap();
    assert!(
        members_payments.is_empty(),
        "nothing is written into the member's payment history",
    );
}
