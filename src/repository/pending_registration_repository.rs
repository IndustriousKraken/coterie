//! Persistence for `pending_guest_registrations` — guest registrations
//! waiting for the address they name to confirm them.
//!
//! Rows are keyed by the SHA-256 of the emailed token; the plaintext is
//! never stored. See [`crate::service::guest_registration_service`] for
//! the flow these methods serve.

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use crate::{
    domain::{PendingRegistration, RegistrationTarget},
    error::{AppError, Result},
};

/// A pending registration to store. `token_hash` is the hash of the
/// token mailed to `guest_email`.
pub struct NewPendingRegistration {
    pub token_hash: String,
    pub target: RegistrationTarget,
    pub guest_name: String,
    pub guest_email: String,
    pub expires_at: DateTime<Utc>,
}

#[async_trait]
pub trait PendingRegistrationRepository: Send + Sync {
    /// Store `new`, unless `max_recent` or more rows already exist for
    /// its email with `created_at` after `since`. Returns whether the
    /// row was stored.
    ///
    /// The count and the insert are ONE statement, so concurrent calls
    /// for one address cannot together exceed the cap. Emails are
    /// compared without regard to case. Every stored row counts, whether
    /// or not it was confirmed since — the cap is on mail sent, not on
    /// links outstanding.
    async fn create_within_cap(
        &self,
        new: NewPendingRegistration,
        max_recent: i64,
        since: DateTime<Utc>,
    ) -> Result<bool>;

    /// The registration stored under `token_hash`, if it has neither
    /// been consumed nor expired. Read-only: looking does not use the
    /// token up.
    async fn find_live(&self, token_hash: &str) -> Result<Option<PendingRegistration>>;

    /// Mark the registration under `token_hash` consumed and return it;
    /// `None` when there is none, it has expired, or it was consumed
    /// already. One guarded UPDATE, so of any number of concurrent calls
    /// at most one gets the row — which is what makes the token
    /// single-use.
    async fn consume(&self, token_hash: &str) -> Result<Option<PendingRegistration>>;

    /// Undo a [`Self::consume`] whose registration then failed, so the
    /// same link can be tried again. Does not move the expiry. An
    /// unknown id is `Ok` and changes nothing.
    async fn release(&self, id: Uuid) -> Result<()>;

    /// Delete every row that expired at or before `cutoff`, consumed or
    /// not. Returns the number removed. Idempotent.
    async fn delete_expired_before(&self, cutoff: DateTime<Utc>) -> Result<u64>;
}

#[derive(FromRow)]
struct PendingRegistrationRow {
    id: String,
    event_id: Option<String>,
    series_id: Option<String>,
    guest_name: String,
    guest_email: String,
    created_at: NaiveDateTime,
    expires_at: NaiveDateTime,
}

const COLUMNS: &str = "id, event_id, series_id, guest_name, guest_email, created_at, expires_at";

pub struct SqlitePendingRegistrationRepository {
    pool: SqlitePool,
}

impl SqlitePendingRegistrationRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    fn row_to_domain(row: PendingRegistrationRow) -> Result<PendingRegistration> {
        let parse = |id: &str| Uuid::parse_str(id).map_err(|e| AppError::Internal(e.to_string()));
        let target = match (&row.event_id, &row.series_id) {
            (Some(event_id), None) => RegistrationTarget::Event(parse(event_id)?),
            (None, Some(series_id)) => RegistrationTarget::Class(parse(series_id)?),
            _ => {
                return Err(AppError::Internal(format!(
                    "Pending registration {} names neither or both of an event and a class",
                    row.id
                )))
            }
        };
        Ok(PendingRegistration {
            id: parse(&row.id)?,
            target,
            guest_name: row.guest_name,
            guest_email: row.guest_email,
            created_at: row.created_at.and_utc(),
            expires_at: row.expires_at.and_utc(),
        })
    }
}

#[async_trait]
impl PendingRegistrationRepository for SqlitePendingRegistrationRepository {
    async fn create_within_cap(
        &self,
        new: NewPendingRegistration,
        max_recent: i64,
        since: DateTime<Utc>,
    ) -> Result<bool> {
        let (event_id, series_id) = match new.target {
            RegistrationTarget::Event(id) => (Some(id.to_string()), None),
            RegistrationTarget::Class(id) => (None, Some(id.to_string())),
        };
        let result = sqlx::query(
            "INSERT INTO pending_guest_registrations \
               (id, token_hash, event_id, series_id, guest_name, guest_email, \
                created_at, expires_at) \
             SELECT ?, ?, ?, ?, ?, ?, ?, ? \
             WHERE (SELECT COUNT(*) FROM pending_guest_registrations \
                    WHERE guest_email = ? COLLATE NOCASE AND created_at > ?) < ?",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&new.token_hash)
        .bind(event_id)
        .bind(series_id)
        .bind(&new.guest_name)
        .bind(&new.guest_email)
        .bind(Utc::now().naive_utc())
        .bind(new.expires_at.naive_utc())
        .bind(&new.guest_email)
        .bind(since.naive_utc())
        .bind(max_recent)
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(result.rows_affected() == 1)
    }

    async fn find_live(&self, token_hash: &str) -> Result<Option<PendingRegistration>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM pending_guest_registrations \
             WHERE token_hash = ? AND consumed_at IS NULL AND expires_at > ?"
        );
        sqlx::query_as::<_, PendingRegistrationRow>(sqlx::AssertSqlSafe(sql))
            .bind(token_hash)
            .bind(Utc::now().naive_utc())
            .fetch_optional(&self.pool)
            .await
            .map_err(AppError::Database)?
            .map(Self::row_to_domain)
            .transpose()
    }

    async fn consume(&self, token_hash: &str) -> Result<Option<PendingRegistration>> {
        let now = Utc::now().naive_utc();
        let sql = format!(
            "UPDATE pending_guest_registrations SET consumed_at = ? \
             WHERE token_hash = ? AND consumed_at IS NULL AND expires_at > ? \
             RETURNING {COLUMNS}"
        );
        sqlx::query_as::<_, PendingRegistrationRow>(sqlx::AssertSqlSafe(sql))
            .bind(now)
            .bind(token_hash)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(AppError::Database)?
            .map(Self::row_to_domain)
            .transpose()
    }

    async fn release(&self, id: Uuid) -> Result<()> {
        sqlx::query("UPDATE pending_guest_registrations SET consumed_at = NULL WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(AppError::Database)?;
        Ok(())
    }

    async fn delete_expired_before(&self, cutoff: DateTime<Utc>) -> Result<u64> {
        let result = sqlx::query("DELETE FROM pending_guest_registrations WHERE expires_at <= ?")
            .bind(cutoff.naive_utc())
            .execute(&self.pool)
            .await
            .map_err(AppError::Database)?;
        Ok(result.rows_affected())
    }
}
