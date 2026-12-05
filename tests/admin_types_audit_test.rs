//! Integration tests for the admin type-mutation handlers. Each of the
//! six mutations (create/update/delete × {event-type, announcement-type,
//! membership-type}) must write exactly one row to `audit_logs` with the
//! expected action / entity_type / old_value / new_value. A final test
//! confirms the fire-and-forget contract: when the `audit_logs` table
//! is unavailable (simulating a transient DB failure), the underlying
//! type mutation still commits.
//!
//! The mutations are posted through the real portal router as the signed-in
//! admin, so the audit row is checked for the request an admin's browser
//! actually sends.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use coterie::{
    api::middleware::auth::CurrentUser,
    domain::{
        BasicTypeKind, CreateBasicTypeRequest, CreateMembershipTypeRequest, Member, MemberStatus,
        UpdateMemberRequest,
    },
    error::AppError,
    repository::{
        BasicTypeRepository, MembershipTypeRepository, SqliteBasicTypeRepository,
        SqliteMembershipTypeRepository,
    },
    service::{
        basic_type_service::BasicTypeService, membership_type_service::MembershipTypeService,
    },
};
use sqlx::SqlitePool;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::fresh_pool_no_seeded_basic_types as fresh_pool;

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

struct H {
    pool: SqlitePool,
    event_svc: Arc<BasicTypeService>,
    announcement_svc: Arc<BasicTypeService>,
    membership_svc: Arc<MembershipTypeService>,
    current_user: CurrentUser,
    app: Router,
    session: String,
}

impl H {
    /// Post a form as the signed-in admin and require that it was
    /// accepted (every successful mutation here answers with a redirect).
    async fn post(&self, uri: &str, fields: &[(&str, &str)]) {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::COOKIE, format!("session={}", self.session))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(serde_urlencoded::to_string(fields).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "POST {uri}");
    }
}

async fn build_harness() -> H {
    let pool = fresh_pool().await.expect("fresh pool");
    let basic_repo: Arc<dyn BasicTypeRepository> =
        Arc::new(SqliteBasicTypeRepository::new(pool.clone()));
    let event_svc = Arc::new(BasicTypeService::new(
        basic_repo.clone(),
        BasicTypeKind::Event,
    ));
    let announcement_svc = Arc::new(BasicTypeService::new(
        basic_repo,
        BasicTypeKind::Announcement,
    ));
    let membership_repo: Arc<dyn MembershipTypeRepository> =
        Arc::new(SqliteMembershipTypeRepository::new(pool.clone()));
    let membership_svc = Arc::new(MembershipTypeService::new(membership_repo));
    let member_id = common::make_member(&pool).await;
    let state = common::build_app_state(pool.clone()).await;
    let members = &state.service_context.member_repo;
    members
        .update(
            member_id,
            UpdateMemberRequest {
                status: Some(MemberStatus::Active),
                ..Default::default()
            },
        )
        .await
        .expect("activate member");
    members.set_admin(member_id, true).await.expect("set admin");
    let (_, session) = state
        .service_context
        .auth_service
        .create_session(member_id, 24)
        .await
        .expect("create session");
    let member = fetch_member(&pool, member_id).await;
    let current_user = CurrentUser { member };

    H {
        pool,
        event_svc,
        announcement_svc,
        membership_svc,
        current_user,
        app: coterie::web::create_web_routes(state),
        session,
    }
}

async fn fetch_member(pool: &SqlitePool, id: Uuid) -> Member {
    use coterie::repository::{MemberRepository, SqliteMemberRepository};
    let repo = SqliteMemberRepository::new(pool.clone());
    MemberRepository::find_by_id(&repo, id)
        .await
        .expect("find_by_id")
        .expect("member exists")
}

#[derive(Debug, Clone)]
struct AuditRow {
    action: String,
    entity_type: String,
    entity_id: String,
    old_value: Option<String>,
    new_value: Option<String>,
    actor_id: Option<String>,
}

async fn fetch_audit_rows(pool: &SqlitePool, entity_type: &str, entity_id: Uuid) -> Vec<AuditRow> {
    sqlx::query_as::<
        _,
        (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
    >(
        "SELECT action, entity_type, entity_id, old_value, new_value, actor_id \
         FROM audit_logs WHERE entity_type = ? AND entity_id = ?",
    )
    .bind(entity_type)
    .bind(entity_id.to_string())
    .fetch_all(pool)
    .await
    .expect("query audit_logs")
    .into_iter()
    .map(
        |(action, entity_type, entity_id, old_value, new_value, actor_id)| AuditRow {
            action,
            entity_type,
            entity_id,
            old_value,
            new_value,
            actor_id,
        },
    )
    .collect()
}

fn basic_fields(name: &str) -> [(&'static str, &str); 2] {
    [("name", name), ("is_active", "on")]
}

fn membership_fields(name: &str) -> [(&'static str, &str); 4] {
    [
        ("name", name),
        ("fee_dollars", "10.00"),
        ("billing_period", "monthly"),
        ("is_active", "on"),
    ]
}

async fn type_id_for(svc: &BasicTypeService, name: &str) -> Uuid {
    svc.list(true)
        .await
        .expect("list")
        .into_iter()
        .find(|t| t.name == name)
        .expect("type exists")
        .id
}

async fn membership_id_for(svc: &MembershipTypeService, name: &str) -> Uuid {
    svc.list(true)
        .await
        .expect("list")
        .into_iter()
        .find(|t| t.name == name)
        .expect("membership type exists")
        .id
}

// ---------------------------------------------------------------------
// Event types
// ---------------------------------------------------------------------

#[tokio::test]
async fn create_event_type_writes_audit_row() {
    let h = build_harness().await;

    h.post(
        "/portal/admin/types/event/new",
        &basic_fields("Workshop"),
    )
    .await;

    let id = type_id_for(&h.event_svc, "Workshop").await;
    let rows = fetch_audit_rows(&h.pool, "event_type", id).await;
    assert_eq!(
        rows.len(),
        1,
        "expected one audit row for create_event_type"
    );
    let row = &rows[0];
    assert_eq!(row.action, "create_event_type");
    assert_eq!(row.entity_type, "event_type");
    assert_eq!(row.entity_id, id.to_string());
    assert_eq!(row.old_value, None);
    assert_eq!(row.new_value.as_deref(), Some("Workshop"));
    assert_eq!(
        row.actor_id.as_deref(),
        Some(h.current_user.member.id.to_string().as_str())
    );
}

#[tokio::test]
async fn update_event_type_writes_audit_row_with_old_and_new_names() {
    let h = build_harness().await;

    let created = h
        .event_svc
        .create(CreateBasicTypeRequest {
            name: "Workshop".to_string(),
            slug: Some("workshop".to_string()),
            description: None,
            color: None,
            icon: None,
        })
        .await
        .expect("seed event type");

    h.post(
        &format!("/portal/admin/types/event/{}", created.id),
        &basic_fields("Tournament"),
    )
    .await;

    let rows = fetch_audit_rows(&h.pool, "event_type", created.id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "update_event_type");
    assert_eq!(row.old_value.as_deref(), Some("Workshop"));
    assert_eq!(row.new_value.as_deref(), Some("Tournament"));
}

#[tokio::test]
async fn delete_event_type_writes_audit_row_with_old_name() {
    let h = build_harness().await;

    let created = h
        .event_svc
        .create(CreateBasicTypeRequest {
            name: "Workshop".to_string(),
            slug: Some("workshop".to_string()),
            description: None,
            color: None,
            icon: None,
        })
        .await
        .expect("seed event type");

    h.post(
        &format!("/portal/admin/types/event/{}/delete", created.id),
        &[],
    )
    .await;

    let rows = fetch_audit_rows(&h.pool, "event_type", created.id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "delete_event_type");
    assert_eq!(row.old_value.as_deref(), Some("Workshop"));
    assert_eq!(row.new_value, None);
}

// ---------------------------------------------------------------------
// Announcement types
// ---------------------------------------------------------------------

#[tokio::test]
async fn create_announcement_type_writes_audit_row() {
    let h = build_harness().await;

    h.post(
        "/portal/admin/types/announcement/new",
        &basic_fields("Newsletter"),
    )
    .await;

    let id = type_id_for(&h.announcement_svc, "Newsletter").await;
    let rows = fetch_audit_rows(&h.pool, "announcement_type", id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "create_announcement_type");
    assert_eq!(row.entity_type, "announcement_type");
    assert_eq!(row.old_value, None);
    assert_eq!(row.new_value.as_deref(), Some("Newsletter"));
}

#[tokio::test]
async fn update_announcement_type_writes_audit_row() {
    let h = build_harness().await;

    let created = h
        .announcement_svc
        .create(CreateBasicTypeRequest {
            name: "Newsletter".to_string(),
            slug: Some("newsletter".to_string()),
            description: None,
            color: None,
            icon: None,
        })
        .await
        .expect("seed announcement type");

    h.post(
        &format!("/portal/admin/types/announcement/{}", created.id),
        &basic_fields("Bulletin"),
    )
    .await;

    let rows = fetch_audit_rows(&h.pool, "announcement_type", created.id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "update_announcement_type");
    assert_eq!(row.old_value.as_deref(), Some("Newsletter"));
    assert_eq!(row.new_value.as_deref(), Some("Bulletin"));
}

#[tokio::test]
async fn delete_announcement_type_writes_audit_row() {
    let h = build_harness().await;

    let created = h
        .announcement_svc
        .create(CreateBasicTypeRequest {
            name: "Newsletter".to_string(),
            slug: Some("newsletter".to_string()),
            description: None,
            color: None,
            icon: None,
        })
        .await
        .expect("seed announcement type");

    h.post(
        &format!("/portal/admin/types/announcement/{}/delete", created.id),
        &[],
    )
    .await;

    let rows = fetch_audit_rows(&h.pool, "announcement_type", created.id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "delete_announcement_type");
    assert_eq!(row.old_value.as_deref(), Some("Newsletter"));
    assert_eq!(row.new_value, None);
}

// ---------------------------------------------------------------------
// Membership types
// ---------------------------------------------------------------------

#[tokio::test]
async fn create_membership_type_writes_audit_row() {
    let h = build_harness().await;

    h.post(
        "/portal/admin/types/membership/new",
        &membership_fields("Annual"),
    )
    .await;

    let id = membership_id_for(&h.membership_svc, "Annual").await;
    let rows = fetch_audit_rows(&h.pool, "membership_type", id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "create_membership_type");
    assert_eq!(row.entity_type, "membership_type");
    assert_eq!(row.old_value, None);
    assert_eq!(row.new_value.as_deref(), Some("Annual"));
}

#[tokio::test]
async fn update_membership_type_writes_audit_row() {
    let h = build_harness().await;

    let created = h
        .membership_svc
        .create(CreateMembershipTypeRequest {
            name: "Annual".to_string(),
            slug: Some("annual".to_string()),
            description: None,
            color: None,
            icon: None,
            fee_cents: 1000,
            billing_period: "monthly".to_string(),
        })
        .await
        .expect("seed membership type");

    h.post(
        &format!("/portal/admin/types/membership/{}", created.id),
        &membership_fields("Premium"),
    )
    .await;

    let rows = fetch_audit_rows(&h.pool, "membership_type", created.id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "update_membership_type");
    assert_eq!(row.old_value.as_deref(), Some("Annual"));
    assert_eq!(row.new_value.as_deref(), Some("Premium"));
}

#[tokio::test]
async fn delete_membership_type_writes_audit_row() {
    let h = build_harness().await;

    let created = h
        .membership_svc
        .create(CreateMembershipTypeRequest {
            name: "Annual".to_string(),
            slug: Some("annual".to_string()),
            description: None,
            color: None,
            icon: None,
            fee_cents: 1000,
            billing_period: "monthly".to_string(),
        })
        .await
        .expect("seed membership type");

    h.post(
        &format!("/portal/admin/types/membership/{}/delete", created.id),
        &[],
    )
    .await;

    let rows = fetch_audit_rows(&h.pool, "membership_type", created.id).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.action, "delete_membership_type");
    assert_eq!(row.old_value.as_deref(), Some("Annual"));
    assert_eq!(row.new_value, None);
}

// ---------------------------------------------------------------------
// In-use deletion is rejected (the Conflict guard, not the happy path)
// ---------------------------------------------------------------------

#[tokio::test]
async fn delete_membership_type_in_use_is_rejected() {
    let h = build_harness().await;

    let created = h
        .membership_svc
        .create(CreateMembershipTypeRequest {
            name: "Annual".to_string(),
            slug: Some("annual".to_string()),
            description: None,
            color: None,
            icon: None,
            fee_cents: 1000,
            billing_period: "monthly".to_string(),
        })
        .await
        .expect("seed membership type");

    // Point the seeded member at the new type so count_usage > 0.
    sqlx::query("UPDATE members SET membership_type_id = ? WHERE id = ?")
        .bind(created.id.to_string())
        .bind(h.current_user.member.id.to_string())
        .execute(&h.pool)
        .await
        .expect("point member at membership type");

    let err = h
        .membership_svc
        .delete(created.id)
        .await
        .expect_err("in-use membership type must not delete");
    match err {
        AppError::Conflict(msg) => {
            assert!(msg.contains("Cannot delete membership type"), "msg: {msg}");
            assert!(msg.contains("Deactivate instead."), "msg: {msg}");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    assert!(
        h.membership_svc
            .get(created.id)
            .await
            .expect("get")
            .is_some(),
        "rejected delete must leave the membership type row intact"
    );
}

#[tokio::test]
async fn delete_event_type_in_use_is_rejected() {
    let h = build_harness().await;

    let created = h
        .event_svc
        .create(CreateBasicTypeRequest {
            name: "Workshop".to_string(),
            slug: Some("workshop".to_string()),
            description: None,
            color: None,
            icon: None,
        })
        .await
        .expect("seed event type");

    // Insert one event referencing the type so count_usage > 0.
    sqlx::query(
        "INSERT INTO events (id, title, event_type, event_type_id, start_time, created_by) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind("Spring Hackathon")
    .bind("Workshop")
    .bind(created.id.to_string())
    .bind("2026-01-01 00:00:00")
    .bind(h.current_user.member.id.to_string())
    .execute(&h.pool)
    .await
    .expect("insert referencing event");

    let err = h
        .event_svc
        .delete(created.id)
        .await
        .expect_err("in-use event type must not delete");
    match err {
        AppError::Conflict(msg) => {
            assert!(msg.contains("Cannot delete event type"), "msg: {msg}");
            assert!(msg.contains("Deactivate instead."), "msg: {msg}");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    assert!(
        h.event_svc.get(created.id).await.expect("get").is_some(),
        "rejected delete must leave the event type row intact"
    );
}

#[tokio::test]
async fn delete_announcement_type_in_use_is_rejected() {
    let h = build_harness().await;

    let created = h
        .announcement_svc
        .create(CreateBasicTypeRequest {
            name: "Newsletter".to_string(),
            slug: Some("newsletter".to_string()),
            description: None,
            color: None,
            icon: None,
        })
        .await
        .expect("seed announcement type");

    // Insert one announcement referencing the type so count_usage > 0.
    sqlx::query(
        "INSERT INTO announcements (id, title, content, announcement_type, announcement_type_id, created_by) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind("Q1 Update")
    .bind("Body text")
    .bind("Newsletter")
    .bind(created.id.to_string())
    .bind(h.current_user.member.id.to_string())
    .execute(&h.pool)
    .await
    .expect("insert referencing announcement");

    let err = h
        .announcement_svc
        .delete(created.id)
        .await
        .expect_err("in-use announcement type must not delete");
    match err {
        AppError::Conflict(msg) => {
            assert!(
                msg.contains("Cannot delete announcement type"),
                "msg: {msg}"
            );
            assert!(msg.contains("Deactivate instead."), "msg: {msg}");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    assert!(
        h.announcement_svc
            .get(created.id)
            .await
            .expect("get")
            .is_some(),
        "rejected delete must leave the announcement type row intact"
    );
}

// ---------------------------------------------------------------------
// Fire-and-forget contract: audit failure does not roll back the mutation
// ---------------------------------------------------------------------

#[tokio::test]
async fn type_mutation_commits_when_audit_insert_fails() {
    let h = build_harness().await;

    // Simulate a misbehaving audit table by dropping it. The audit
    // service's INSERT will fail; per the fire-and-forget contract the
    // handler must still complete the type mutation.
    sqlx::query("DROP TABLE audit_logs")
        .execute(&h.pool)
        .await
        .expect("drop audit_logs");

    h.post(
        "/portal/admin/types/event/new",
        &basic_fields("Workshop"),
    )
    .await;

    // The mutation must still have happened despite the audit failure.
    let exists = h
        .event_svc
        .list(true)
        .await
        .expect("list")
        .into_iter()
        .any(|t| t.name == "Workshop");
    assert!(
        exists,
        "type mutation should commit even when audit insert errors"
    );
}
