//! Persistence for incomplete drafts of the admin "new event" / "new
//! announcement" forms (migration 051).

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use crate::{
    domain::{FormDraft, FormDraftContent, FormDraftCounts, FormDraftKind},
    error::{AppError, Result},
};

/// Every lookup is scoped by kind, so an announcement draft's id never
/// resolves under the event routes (and the reverse).
#[async_trait]
pub trait FormDraftRepository: Send + Sync {
    /// Insert a new draft under a fresh id.
    async fn create(
        &self,
        kind: FormDraftKind,
        created_by: Uuid,
        content: FormDraftContent,
    ) -> Result<FormDraft>;

    async fn find(&self, kind: FormDraftKind, id: Uuid) -> Result<Option<FormDraft>>;

    /// All drafts of `kind`, most recently touched first.
    async fn list(&self, kind: FormDraftKind) -> Result<Vec<FormDraft>>;

    async fn counts(&self) -> Result<FormDraftCounts>;

    /// Replace a draft's content in place. Last write wins: drafts are
    /// shared by all admins and carry no version. `None` when the draft
    /// no longer exists — the caller decides what to do with the content
    /// (nothing is inserted here).
    async fn update(
        &self,
        kind: FormDraftKind,
        id: Uuid,
        content: FormDraftContent,
    ) -> Result<Option<FormDraft>>;

    /// Delete a draft and hand back the row that was removed, so the
    /// caller can clean up its image. A single statement: of two
    /// concurrent deletes exactly one gets the row, the other `None`.
    /// Deleting a draft that is already gone is not an error.
    async fn delete(&self, kind: FormDraftKind, id: Uuid) -> Result<Option<FormDraft>>;

    /// Whether a saved event or announcement points at `image_url`. A
    /// draft's image file may only be removed from disk when this is
    /// false.
    async fn image_in_use(&self, image_url: &str) -> Result<bool>;
}

#[derive(FromRow)]
struct FormDraftRow {
    id: String,
    kind: String,
    created_by: Option<String>,
    created_by_name: Option<String>,
    form_json: String,
    image_url: Option<String>,
    errors_json: String,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
}

fn row_to_draft(row: FormDraftRow) -> Result<FormDraft> {
    Ok(FormDraft {
        id: Uuid::parse_str(&row.id).map_err(|e| AppError::Internal(e.to_string()))?,
        kind: FormDraftKind::from_str(&row.kind)
            .ok_or_else(|| AppError::Internal(format!("Invalid draft kind: {}", row.kind)))?,
        created_by: row
            .created_by
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok()),
        created_by_name: row.created_by_name,
        form_json: row.form_json,
        image_url: row.image_url,
        // The list is only ever shown to the admin; one that cannot be
        // read is shown as no recorded problems rather than failing the
        // whole draft.
        errors: serde_json::from_str(&row.errors_json).unwrap_or_default(),
        created_at: DateTime::from_naive_utc_and_offset(row.created_at, Utc),
        updated_at: DateTime::from_naive_utc_and_offset(row.updated_at, Utc),
    })
}

fn errors_json(errors: &[String]) -> Result<String> {
    serde_json::to_string(errors).map_err(|e| AppError::Internal(e.to_string()))
}

const SELECT: &str = "SELECT d.id, d.kind, d.created_by, m.full_name AS created_by_name, \
     d.form_json, d.image_url, d.errors_json, d.created_at, d.updated_at \
     FROM admin_form_drafts d LEFT JOIN members m ON m.id = d.created_by";

pub struct SqliteFormDraftRepository {
    pool: SqlitePool,
}

impl SqliteFormDraftRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl FormDraftRepository for SqliteFormDraftRepository {
    async fn create(
        &self,
        kind: FormDraftKind,
        created_by: Uuid,
        content: FormDraftContent,
    ) -> Result<FormDraft> {
        let id = Uuid::new_v4();
        let now = Utc::now().naive_utc();
        sqlx::query(
            "INSERT INTO admin_form_drafts \
             (id, kind, created_by, form_json, image_url, errors_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(kind.as_str())
        .bind(created_by.to_string())
        .bind(&content.form_json)
        .bind(&content.image_url)
        .bind(errors_json(&content.errors)?)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;

        self.find(kind, id)
            .await?
            .ok_or_else(|| AppError::Internal("draft vanished after insert".to_string()))
    }

    async fn find(&self, kind: FormDraftKind, id: Uuid) -> Result<Option<FormDraft>> {
        let row = sqlx::query_as::<_, FormDraftRow>(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE d.kind = ? AND d.id = ?"
        )))
        .bind(kind.as_str())
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::Database)?;
        row.map(row_to_draft).transpose()
    }

    async fn list(&self, kind: FormDraftKind) -> Result<Vec<FormDraft>> {
        let rows = sqlx::query_as::<_, FormDraftRow>(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE d.kind = ? ORDER BY d.updated_at DESC, d.id"
        )))
        .bind(kind.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::Database)?;
        rows.into_iter().map(row_to_draft).collect()
    }

    async fn counts(&self) -> Result<FormDraftCounts> {
        let (events, announcements): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(kind = 'event'), 0), COALESCE(SUM(kind = 'announcement'), 0) \
             FROM admin_form_drafts",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(FormDraftCounts {
            events,
            announcements,
        })
    }

    async fn update(
        &self,
        kind: FormDraftKind,
        id: Uuid,
        content: FormDraftContent,
    ) -> Result<Option<FormDraft>> {
        let result = sqlx::query(
            "UPDATE admin_form_drafts \
             SET form_json = ?, image_url = ?, errors_json = ?, updated_at = ? \
             WHERE kind = ? AND id = ?",
        )
        .bind(&content.form_json)
        .bind(&content.image_url)
        .bind(errors_json(&content.errors)?)
        .bind(Utc::now().naive_utc())
        .bind(kind.as_str())
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;

        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.find(kind, id).await
    }

    async fn delete(&self, kind: FormDraftKind, id: Uuid) -> Result<Option<FormDraft>> {
        let row = sqlx::query_as::<_, FormDraftRow>(
            "DELETE FROM admin_form_drafts WHERE kind = ? AND id = ? \
             RETURNING id, kind, created_by, NULL AS created_by_name, \
                       form_json, image_url, errors_json, created_at, updated_at",
        )
        .bind(kind.as_str())
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::Database)?;
        row.map(row_to_draft).transpose()
    }

    async fn image_in_use(&self, image_url: &str) -> Result<bool> {
        let (in_use,): (bool,) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM events WHERE image_url = ?1) \
                 OR EXISTS(SELECT 1 FROM announcements WHERE image_url = ?1)",
        )
        .bind(image_url)
        .fetch_one(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(in_use)
    }
}
