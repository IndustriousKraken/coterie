//! Requests to move an account to a new email address, waiting on proof
//! that the member can read mail there.
//!
//! Same lifecycle as the tokens in [`super::email_tokens`]: the link's
//! token is mailed, only its hash is stored, and it works once and for a
//! limited time. The difference is that a request carries the address it
//! was made for, and is only usable by the member who made it.

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::{
    email_tokens::CreatedToken,
    tokens::{generate_token, hash_token},
};
use crate::error::{AppError, Result};

/// How long the mailed link works.
pub const REQUEST_TTL: Duration = Duration::hours(24);

/// A request that can still be confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEmailChange {
    pub new_email: String,
    pub expires_at: DateTime<Utc>,
}

/// Record a request for `member_id` to move to `new_email` and return
/// the token to mail there. Retires the member's earlier unused requests
/// in the same transaction, so at most one link per member works.
pub async fn create(pool: &SqlitePool, member_id: Uuid, new_email: &str) -> Result<CreatedToken> {
    let token = generate_token();
    let expires_at = Utc::now() + REQUEST_TTL;

    let mut tx = pool.begin().await.map_err(AppError::Database)?;
    sqlx::query(
        "UPDATE email_change_requests SET consumed_at = CURRENT_TIMESTAMP \
         WHERE member_id = ? AND consumed_at IS NULL",
    )
    .bind(member_id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(AppError::Database)?;
    sqlx::query(
        "INSERT INTO email_change_requests (id, member_id, new_email, token_hash, expires_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(member_id.to_string())
    .bind(new_email)
    .bind(hash_token(&token))
    .bind(expires_at.naive_utc())
    .execute(&mut *tx)
    .await
    .map_err(AppError::Database)?;
    tx.commit().await.map_err(AppError::Database)?;

    Ok(CreatedToken { token, expires_at })
}

fn pending(row: Option<(String, NaiveDateTime)>) -> Option<PendingEmailChange> {
    row.map(|(new_email, expires_at)| PendingEmailChange {
        new_email,
        expires_at: expires_at.and_utc(),
    })
}

/// The request `token` belongs to, if `member_id` made it and it can
/// still be confirmed. Reads only: showing the confirmation prompt must
/// not use the link up.
pub async fn find_live(
    pool: &SqlitePool,
    token: &str,
    member_id: Uuid,
) -> Result<Option<PendingEmailChange>> {
    let row = sqlx::query_as(
        "SELECT new_email, expires_at FROM email_change_requests \
         WHERE token_hash = ? AND member_id = ? AND consumed_at IS NULL AND expires_at > ?",
    )
    .bind(hash_token(token))
    .bind(member_id.to_string())
    .bind(Utc::now().naive_utc())
    .fetch_optional(pool)
    .await
    .map_err(AppError::Database)?;
    Ok(pending(row))
}

/// The member's request that is still waiting, if any.
pub async fn pending_for_member(
    pool: &SqlitePool,
    member_id: Uuid,
) -> Result<Option<PendingEmailChange>> {
    let row = sqlx::query_as(
        "SELECT new_email, expires_at FROM email_change_requests \
         WHERE member_id = ? AND consumed_at IS NULL AND expires_at > ? \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(member_id.to_string())
    .bind(Utc::now().naive_utc())
    .fetch_optional(pool)
    .await
    .map_err(AppError::Database)?;
    Ok(pending(row))
}

/// Use the link up and return the address it was mailed to. `None` for
/// a token that is unknown, expired, already used, or another member's.
/// One atomic update, so of two concurrent confirmations one succeeds.
pub async fn consume(pool: &SqlitePool, token: &str, member_id: Uuid) -> Result<Option<String>> {
    let now = Utc::now().naive_utc();
    let row: Option<(String,)> = sqlx::query_as(
        "UPDATE email_change_requests SET consumed_at = ? \
         WHERE token_hash = ? AND member_id = ? AND consumed_at IS NULL AND expires_at > ? \
         RETURNING new_email",
    )
    .bind(now)
    .bind(hash_token(token))
    .bind(member_id.to_string())
    .bind(now)
    .fetch_optional(pool)
    .await
    .map_err(AppError::Database)?;
    Ok(row.map(|(new_email,)| new_email))
}
