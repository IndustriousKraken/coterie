//! Single-use, time-limited tokens used for email verification and
//! password reset. Both table types share an identical shape and
//! lifecycle: create (hash stored, plaintext emailed), consume
//! (atomic update of `consumed_at`), and prune expired rows.
//!
//! Only the hash is stored. The plaintext exists in the emailed URL
//! and in memory while a request is handled. It also arrives back in a
//! query string (`/reset-password?token=…`, `/verify?token=…`), which
//! is why request tracing records the path alone
//! (`util::request_log`); a reverse proxy's own access log is outside
//! that. The one place the application writes it out is email mode
//! `log`, which prints the message body, link included, at debug level.

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::tokens::{generate_token, hash_token};
use crate::error::{AppError, Result};

pub struct CreatedToken {
    /// Plaintext token to include in the emailed URL. Never stored.
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

pub struct ConsumedToken {
    pub member_id: Uuid,
}

// --- Private SQL helpers (table-parameterized) ----------------------------

async fn insert_token(
    conn: &mut sqlx::SqliteConnection,
    table: &'static str,
    member_id: Uuid,
    ttl: Duration,
) -> Result<CreatedToken> {
    let token = generate_token();
    let token_hash = hash_token(&token);
    let id = Uuid::new_v4().to_string();
    let expires_at = Utc::now() + ttl;
    let expires_at_naive = expires_at.naive_utc();

    // Table name is a fixed &'static str selected by the caller,
    // never user input — no SQL-injection risk in the format!.
    let sql = format!(
        "INSERT INTO {} (id, member_id, token_hash, expires_at) VALUES (?, ?, ?, ?)",
        table
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&id)
        .bind(member_id.to_string())
        .bind(&token_hash)
        .bind(expires_at_naive)
        .execute(conn)
        .await
        .map_err(AppError::Database)?;

    Ok(CreatedToken { token, expires_at })
}

async fn consume_token(
    pool: &SqlitePool,
    table: &'static str,
    token: &str,
) -> Result<Option<ConsumedToken>> {
    let token_hash = hash_token(token);
    let now_naive = Utc::now().naive_utc();

    // Atomically flip `consumed_at`. The WHERE clause ensures we
    // only succeed on an unexpired, unconsumed token. RETURNING
    // gives us the member_id in a single round-trip.
    let sql = format!(
        "UPDATE {} \
         SET consumed_at = ? \
         WHERE token_hash = ? AND consumed_at IS NULL AND expires_at > ? \
         RETURNING member_id",
        table
    );

    let row: Option<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now_naive)
        .bind(&token_hash)
        .bind(now_naive)
        .fetch_optional(pool)
        .await
        .map_err(AppError::Database)?;

    Ok(match row {
        Some((member_id_str,)) => {
            let member_id =
                Uuid::parse_str(&member_id_str).map_err(|e| AppError::Internal(e.to_string()))?;
            Some(ConsumedToken { member_id })
        }
        None => None,
    })
}

async fn invalidate_for_member_in_table(
    pool: &SqlitePool,
    table: &'static str,
    member_id: Uuid,
) -> Result<()> {
    let sql = format!(
        "UPDATE {} SET consumed_at = CURRENT_TIMESTAMP \
         WHERE member_id = ? AND consumed_at IS NULL",
        table
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(member_id.to_string())
        .execute(pool)
        .await
        .map_err(AppError::Database)?;
    Ok(())
}

async fn cleanup_expired_in_table(pool: &SqlitePool, table: &'static str) -> Result<u64> {
    let sql = format!("DELETE FROM {} WHERE expires_at <= ?", table);
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(Utc::now().naive_utc())
        .execute(pool)
        .await
        .map_err(AppError::Database)?;
    Ok(result.rows_affected())
}

/// How long an expired token row is kept before [`prune_expired_tokens`]
/// removes it. It stopped being a credential when it expired; it is
/// kept this long so that a late click on an old reset link is still
/// logged as "expired" rather than "unknown".
pub const EXPIRED_TOKEN_RETENTION: Duration = Duration::days(7);

/// Delete reset tokens, verification tokens and email-change requests
/// that expired more than [`EXPIRED_TOKEN_RETENTION`] ago, consumed or
/// not. Returns the rows removed as `(reset, verification, email
/// change)`. Idempotent; run from the hourly maintenance task so none of
/// the tables grows for the life of the install.
pub async fn prune_expired_tokens(pool: &SqlitePool) -> Result<(u64, u64, u64)> {
    let cutoff = (Utc::now() - EXPIRED_TOKEN_RETENTION).naive_utc();
    let mut removed = [0u64; 3];
    for (slot, table) in [
        "password_reset_tokens",
        "email_verification_tokens",
        "email_change_requests",
    ]
    .into_iter()
    .enumerate()
    {
        let sql = format!("DELETE FROM {} WHERE expires_at <= ?", table);
        removed[slot] = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(cutoff)
            .execute(pool)
            .await
            .map_err(AppError::Database)?
            .rows_affected();
    }
    Ok((removed[0], removed[1], removed[2]))
}

// --- Public free functions: verification tokens --------------------------

pub async fn create_verification_token(
    pool: &SqlitePool,
    member_id: Uuid,
    ttl: Duration,
) -> Result<CreatedToken> {
    let mut conn = pool.acquire().await.map_err(AppError::Database)?;
    insert_token(&mut *conn, "email_verification_tokens", member_id, ttl).await
}

pub async fn consume_verification_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<ConsumedToken>> {
    consume_token(pool, "email_verification_tokens", token).await
}

pub async fn invalidate_verification_tokens_for_member(
    pool: &SqlitePool,
    member_id: Uuid,
) -> Result<()> {
    invalidate_for_member_in_table(pool, "email_verification_tokens", member_id).await
}

#[allow(dead_code)]
pub async fn cleanup_expired_verification_tokens(pool: &SqlitePool) -> Result<u64> {
    cleanup_expired_in_table(pool, "email_verification_tokens").await
}

// --- Public free functions: password-reset tokens ------------------------

/// Issue a reset token for the member and retire every earlier one
/// they have not used, in one transaction: at most one reset link per
/// member is live at a time, so repeated requests replace the link
/// instead of piling up valid ones.
pub async fn create_password_reset_token(
    pool: &SqlitePool,
    member_id: Uuid,
    ttl: Duration,
) -> Result<CreatedToken> {
    let mut tx = pool.begin().await.map_err(AppError::Database)?;
    sqlx::query(
        "UPDATE password_reset_tokens SET consumed_at = CURRENT_TIMESTAMP \
         WHERE member_id = ? AND consumed_at IS NULL",
    )
    .bind(member_id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(AppError::Database)?;
    let created = insert_token(&mut *tx, "password_reset_tokens", member_id, ttl).await?;
    tx.commit().await.map_err(AppError::Database)?;
    Ok(created)
}

pub async fn consume_password_reset_token(
    pool: &SqlitePool,
    token: &str,
) -> Result<Option<ConsumedToken>> {
    consume_token(pool, "password_reset_tokens", token).await
}

/// Why a reset-token consume attempt failed.
///
/// `consume_token` collapses every failure into `None` — correct for the
/// response (the member is told the same thing either way) but useless to
/// an operator, because "I never got in via the reset link" has several
/// distinct causes. Computed only on the failure path, so a successful
/// reset still costs one round-trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetTokenDenial {
    Expired,
    AlreadyUsed,
    /// No such token — never issued, mistyped, or already superseded and
    /// pruned.
    Unknown,
}

impl ResetTokenDenial {
    pub fn slug(self) -> &'static str {
        match self {
            Self::Expired => "token_expired",
            Self::AlreadyUsed => "token_already_used",
            Self::Unknown => "token_unknown",
        }
    }
}

/// Classify a failed `consume_password_reset_token`. Any DB error here is
/// reported as `Unknown` rather than surfaced: this runs purely to make a
/// log line specific, and must never turn a reset failure into a 500.
pub async fn classify_password_reset_failure(pool: &SqlitePool, token: &str) -> ResetTokenDenial {
    let token_hash = hash_token(token);
    let row: Option<(Option<NaiveDateTime>, NaiveDateTime)> = sqlx::query_as(
        "SELECT consumed_at, expires_at FROM password_reset_tokens WHERE token_hash = ?",
    )
    .bind(&token_hash)
    .fetch_optional(pool)
    .await
    .unwrap_or(None);

    match row {
        None => ResetTokenDenial::Unknown,
        // Expiry is checked FIRST because it is unambiguous. `consumed_at`
        // is also set when a newer token is issued for the member and by
        // the sweep a successful reset runs over every outstanding one,
        // so a stale-and-swept token would otherwise be reported as "you
        // already used this" when the member never clicked it at all.
        Some((_, expires_at)) if expires_at <= Utc::now().naive_utc() => ResetTokenDenial::Expired,
        Some((Some(_), _)) => ResetTokenDenial::AlreadyUsed,
        // Unconsumed and unexpired, yet the consume failed — a racing
        // request took it between the two queries.
        Some(_) => ResetTokenDenial::AlreadyUsed,
    }
}

pub async fn invalidate_password_reset_tokens_for_member(
    pool: &SqlitePool,
    member_id: Uuid,
) -> Result<()> {
    invalidate_for_member_in_table(pool, "password_reset_tokens", member_id).await
}

#[allow(dead_code)]
pub async fn cleanup_expired_password_reset_tokens(pool: &SqlitePool) -> Result<u64> {
    cleanup_expired_in_table(pool, "password_reset_tokens").await
}
