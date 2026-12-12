use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use crate::{
    domain::{BillingMode, CreateMemberRequest, Member, MemberStatus, UpdateMemberRequest},
    error::{AppError, Result},
};

/// Inputs for `MemberRepository::search`. Strongly-typed so the
/// caller can't pass an unknown sort field and the impl can map
/// `MemberSortField` → column name in one place (no string-debug
/// sort keys, no SQL injection risk).
#[derive(Debug, Clone)]
pub struct MemberQuery {
    /// Case-insensitive substring match on `full_name`, `email`, and
    /// `username`. `None` or empty string skips the filter.
    pub search: Option<String>,
    /// Filter to exactly one status. `None` skips the filter.
    pub status: Option<crate::domain::MemberStatus>,
    /// Filter to exactly one membership type by FK. `None` skips.
    pub membership_type_id: Option<Uuid>,
    pub sort: MemberSortField,
    pub order: SortOrder,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone, Copy)]
pub enum MemberSortField {
    Name,
    Status,
    MembershipType,
    Joined,
    DuesPaidUntil,
}

#[derive(Debug, Clone, Copy)]
pub enum SortOrder {
    Asc,
    Desc,
}

/// Flat DTO containing exactly the columns the admin CSV export emits.
/// Joined against `membership_types` so the type name is denormalized
/// into `membership_type` (rather than the FK), which keeps the
/// handler from needing a second per-row lookup.
#[derive(Debug, Clone)]
pub struct MemberExportRow {
    pub id: Uuid,
    pub email: String,
    pub username: String,
    pub full_name: String,
    pub status: MemberStatus,
    pub membership_type: String,
    pub joined_at: DateTime<Utc>,
    pub dues_paid_until: Option<DateTime<Utc>>,
    pub is_admin: bool,
    pub bypass_dues: bool,
    pub discord_id: Option<String>,
    pub email_verified_at: Option<DateTime<Utc>>,
    pub notes: Option<String>,
}

#[async_trait]
pub trait MemberRepository: Send + Sync {
    /// Insert a new `Pending` member. Refuses, with `BadRequest` and
    /// before anything is written, a username that fails
    /// [`crate::domain::validate_username`] — this is the one door every
    /// creation path shares, so the rule cannot be skipped by adding a
    /// new path. A duplicate email or username surfaces as the
    /// database's unique-constraint error.
    async fn create(&self, member: CreateMemberRequest) -> Result<Member>;
    /// How many stored usernames contain `@`. Read-only. Such rows can
    /// only predate the username rule; the startup check reports the
    /// count so an operator can rename them.
    async fn count_usernames_containing_at(&self) -> Result<i64>;
    async fn find_by_id(&self, id: Uuid) -> Result<Option<Member>>;
    async fn find_by_email(&self, email: &str) -> Result<Option<Member>>;
    async fn find_by_username(&self, username: &str) -> Result<Option<Member>>;
    /// Record that a signup for the already-registered `email` asked for
    /// `username`, so later signups see the username as taken exactly as
    /// they would had an account been created. Idempotent: the first hold
    /// on a username stands and later calls change nothing. Holds are
    /// never released; a member row with that username supersedes one.
    async fn hold_username(&self, username: &str, email: &str) -> Result<()>;
    /// The email a username is held for, if any. Read-only.
    async fn username_held_for(&self, username: &str) -> Result<Option<String>>;
    /// Every member with a non-empty `discord_id`, regardless of
    /// status. Used by the Discord reconcile sweep so we can catch
    /// drift on Active / Honorary / Expired / Suspended members in
    /// one pass.
    async fn list_with_discord_id(&self) -> Result<Vec<Member>>;
    async fn update(&self, id: Uuid, update: UpdateMemberRequest) -> Result<Member>;
    async fn set_admin(&self, id: Uuid, is_admin: bool) -> Result<Member>;
    /// Number of members with the admin flag set. Used by the
    /// last-admin guard: a zero-admin database locks operators out AND
    /// re-arms the unauthenticated /setup page on restart.
    async fn count_admins(&self) -> Result<i64>;
    /// Every member with the admin flag set, **whatever their status
    /// and whether or not their email is verified**, oldest account
    /// first (`created_at`, then `id`, so the order is stable). Read-only
    /// and unpaginated — the admin set is small by construction.
    ///
    /// Deliberately unfiltered: deciding which admins are *reachable* is
    /// the notification policy's job (it reports the ones it skips and
    /// why), and a filter here would hide exactly the rows that
    /// explanation needs.
    async fn list_admins(&self) -> Result<Vec<Member>>;
    /// Hard-delete a member row. Dependent rows with `ON DELETE
    /// CASCADE` (profile, sessions, saved cards, scheduled payments,
    /// tokens, attendance) go with it; rows WITHOUT a cascade
    /// (payments, authored events/announcements, audit entries) make
    /// the DELETE fail with an FK violation — callers guard first
    /// (see `MemberService::delete`). NotFound on zero rows.
    async fn delete(&self, id: Uuid) -> Result<()>;
    /// Stamp `email_verified_at` if it is still NULL. Returns whether
    /// **this call** made the transition: `false` for an already-verified
    /// member or an unknown id. Conditional on the NULL in SQL, so of two
    /// concurrent calls exactly one sees `true` — which is what lets a
    /// caller attach a once-only side effect to verification.
    async fn mark_email_verified(&self, id: Uuid) -> Result<bool>;
    /// Replace the member's password hash and, in the same transaction,
    /// delete their `pending_logins`. A pending login is proof that the
    /// OLD password was presented; left in place it could still be
    /// completed with a second-factor code for up to five minutes after
    /// the password was changed or reset. Done here, not by the callers,
    /// so every way of setting a password gets it. Sessions are the
    /// caller's to end (`AuthService::invalidate_all_sessions`). An
    /// unknown id is `Ok` and changes nothing.
    async fn update_password_hash(&self, id: Uuid, password_hash: &str) -> Result<()>;
    /// Move the member to `new_email`, in one transaction with the
    /// retirement of everything that was issued for the old address: the
    /// member's unused password-reset tokens, email-verification tokens
    /// and email-change requests. `verified` says whether the member has
    /// shown they can read mail at the new address; it stamps or clears
    /// `email_verified_at`.
    ///
    /// `Conflict` when another member holds the address (compared
    /// without regard to case), decided by the unique index so two
    /// concurrent changes to one address cannot both succeed. `NotFound`
    /// for an unknown id. Either way nothing is changed. Sessions are
    /// left alone.
    async fn change_email(&self, id: Uuid, new_email: &str, verified: bool) -> Result<()>;
    /// Set or clear the member's Discord snowflake ID. `None` clears it.
    /// Validation is the caller's responsibility (see
    /// `integrations::discord::is_valid_snowflake`).
    async fn update_discord_id(&self, id: Uuid, discord_id: Option<&str>) -> Result<()>;
    /// Filtered, sorted, paginated lookup. Used by the admin members
    /// page; replaces the previous "list 1000 then filter in Rust"
    /// shape (which silently dropped rows past 1000 and used
    /// `format!("{:?}", status)` as a sort key tied to the Debug
    /// derive). Returns `(rows, total_match_count)` so the caller can
    /// compute total pages without a second round trip.
    async fn search(&self, query: MemberQuery) -> Result<(Vec<Member>, i64)>;
    /// Like `search` but returns flat rows joined against
    /// `membership_types` for the display name, with pagination
    /// removed. Used by the admin CSV export — the export wants
    /// every matching row, not a page. `MemberQuery::limit` and
    /// `MemberQuery::offset` are ignored here; sort still applies.
    async fn export_rows(&self, filter: MemberQuery) -> Result<Vec<MemberExportRow>>;
    /// Set the member's `dues_paid_until`, revive Expired→Active in
    /// the same UPDATE, and clear the dues-reminder flag so the next
    /// dues cycle can re-fire a reminder. Suspended/Honorary/Pending
    /// statuses are left untouched. This is the single source of
    /// truth for "a payment was just recorded" — every membership
    /// payment path goes through here.
    async fn set_dues_paid_until_with_revival(
        &self,
        id: Uuid,
        new_dues_paid_until: chrono::DateTime<chrono::Utc>,
    ) -> Result<()>;
    /// Inverse of `set_dues_paid_until_with_revival`: backdate
    /// `dues_paid_until` to yesterday and flip Active→Expired in the
    /// same UPDATE. Pending/Suspended/Honorary are left alone (same
    /// asymmetric carve-outs as revival). Used by the admin "expire
    /// now" action; the billing runner would do this on its next tick
    /// anyway, but admins reasonably expect the change to be live
    /// immediately.
    async fn expire_dues_now(&self, id: Uuid) -> Result<()>;
    /// Stamp `dues_reminder_sent_at = CURRENT_TIMESTAMP`. Called from
    /// the dues-reminder runner once the email has gone out, so the
    /// next sweep won't re-send for this dues cycle. Cleared on
    /// payment via `set_dues_paid_until_with_revival`.
    async fn set_dues_reminder_sent(&self, id: Uuid) -> Result<()>;
    /// Update billing mode and subscription id atomically. Pass
    /// `Some(&id)` to set the Stripe subscription id, `None` to clear
    /// it (the right move when leaving `StripeSubscription`). Used by
    /// the auto-renew lifecycle in `BillingService` and by the
    /// Stripe webhook handler when a subscription gets cancelled
    /// out-of-band.
    async fn set_billing_mode(
        &self,
        id: Uuid,
        mode: BillingMode,
        stripe_subscription_id: Option<&str>,
    ) -> Result<()>;
    /// Persist the Stripe customer id for a member. Customer ids are
    /// created lazily on first charge / SetupIntent so this gets
    /// called exactly once per member's lifetime.
    async fn set_stripe_customer_id(&self, id: Uuid, customer_id: &str) -> Result<()>;
    /// Reverse of `stripe_customer_id` — given the Stripe-side id,
    /// find the Coterie member. The webhook handlers use this to
    /// route Stripe events back onto the right row.
    async fn find_by_stripe_customer_id(&self, customer_id: &str) -> Result<Option<Member>>;
    /// Every member that has a `stripe_customer_id` set. Drives the
    /// one-time Stripe payment-history / saved-card backfill, which
    /// pages each such customer's charges and cards.
    async fn list_with_stripe_customer_id(&self) -> Result<Vec<Member>>;
    /// Count of members currently in a given billing mode. Drives
    /// the admin "Stripe-sub members remaining" badge.
    async fn count_by_billing_mode(&self, mode: BillingMode) -> Result<i64>;
    /// Member ids in a given billing mode. Used by the bulk-migrate
    /// job that flips every `stripe_subscription` member to
    /// `coterie_managed`.
    async fn list_ids_by_billing_mode(&self, mode: BillingMode) -> Result<Vec<Uuid>>;
}

// Database row struct that matches SQLite schema
#[derive(FromRow)]
struct MemberRow {
    id: String,
    email: String,
    username: String,
    full_name: String,
    status: String,
    membership_type_id: String,
    joined_at: NaiveDateTime,
    expires_at: Option<NaiveDateTime>,
    dues_paid_until: Option<NaiveDateTime>,
    bypass_dues: i32,
    is_admin: i32,
    notes: Option<String>,
    stripe_customer_id: Option<String>,
    stripe_subscription_id: Option<String>,
    billing_mode: String,
    email_verified_at: Option<NaiveDateTime>,
    dues_reminder_sent_at: Option<NaiveDateTime>,
    discord_id: Option<String>,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
}

pub struct SqliteMemberRepository {
    pool: SqlitePool,
}

impl SqliteMemberRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    fn row_to_member(row: MemberRow) -> Result<Member> {
        let membership_type_id = Uuid::parse_str(&row.membership_type_id)
            .map_err(|e| AppError::Internal(e.to_string()))?;

        let billing_mode = BillingMode::from_str(&row.billing_mode).unwrap_or(BillingMode::Manual);

        Ok(Member {
            id: Uuid::parse_str(&row.id).map_err(|e| AppError::Internal(e.to_string()))?,
            email: row.email,
            username: row.username,
            full_name: row.full_name,
            status: Self::parse_member_status(&row.status)?,
            membership_type_id,
            joined_at: DateTime::from_naive_utc_and_offset(row.joined_at, Utc),
            expires_at: row
                .expires_at
                .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
            dues_paid_until: row
                .dues_paid_until
                .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
            bypass_dues: row.bypass_dues != 0,
            is_admin: row.is_admin != 0,
            notes: row.notes,
            stripe_customer_id: row.stripe_customer_id,
            stripe_subscription_id: row.stripe_subscription_id,
            billing_mode,
            email_verified_at: row
                .email_verified_at
                .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
            dues_reminder_sent_at: row
                .dues_reminder_sent_at
                .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
            discord_id: row.discord_id,
            created_at: DateTime::from_naive_utc_and_offset(row.created_at, Utc),
            updated_at: DateTime::from_naive_utc_and_offset(row.updated_at, Utc),
        })
    }

    fn parse_member_status(s: &str) -> Result<MemberStatus> {
        MemberStatus::from_str(s)
            .ok_or_else(|| AppError::Internal(format!("Invalid member status: {}", s)))
    }

    /// Resolve a `CreateMemberRequest`'s membership_type_id, defaulting
    /// to the first `is_active` row in `membership_types` (sort_order
    /// ASC, name ASC) when the caller didn't provide one. Errors if no
    /// active type exists — an org with no active types can't accept
    /// signups, and silently picking an inactive type would mask the
    /// misconfiguration.
    async fn resolve_membership_type_id(&self, supplied: Option<Uuid>) -> Result<Uuid> {
        if let Some(id) = supplied {
            return Ok(id);
        }
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT id FROM membership_types \
             WHERE is_active = 1 \
             ORDER BY sort_order ASC, name ASC \
             LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::Database)?;

        match row {
            Some((id_str,)) => {
                Uuid::parse_str(&id_str).map_err(|e| AppError::Internal(e.to_string()))
            }
            None => Err(AppError::BadRequest(
                "No active membership types configured — admin must create one before \
                 members can be added."
                    .to_string(),
            )),
        }
    }
}

#[async_trait]
impl MemberRepository for SqliteMemberRepository {
    async fn count_usernames_containing_at(&self) -> Result<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM members WHERE instr(username, '@') > 0")
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::Database)
    }

    async fn create(&self, request: CreateMemberRequest) -> Result<Member> {
        crate::domain::validate_username(&request.username)
            .map_err(|reason| AppError::BadRequest(reason.to_string()))?;

        let id = Uuid::new_v4();
        let now = Utc::now();
        let status = MemberStatus::Pending;
        let membership_type_id = self
            .resolve_membership_type_id(request.membership_type_id)
            .await?;

        // Hash the password with argon2
        use argon2::password_hash::{rand_core::OsRng, SaltString};
        use argon2::{Argon2, PasswordHasher};

        let salt = SaltString::generate(&mut OsRng);
        let argon2 = Argon2::default();

        let password_hash = argon2
            .hash_password(request.password.as_bytes(), &salt)
            .map_err(|e| AppError::Internal(e.to_string()))?
            .to_string();

        let status_str = status.as_str();
        let id_str = id.to_string();
        let mt_id_str = membership_type_id.to_string();
        let now_naive = now.naive_utc();
        // Bulk-import billing-migration fields. When None, fall back to
        // the same defaults the prior INSERT shape produced: `joined_at`
        // defaults to `now`, the rest to SQL NULL.
        let joined_at_naive = request
            .joined_at
            .map(|dt| dt.naive_utc())
            .unwrap_or(now_naive);
        let dues_paid_until_naive = request.dues_paid_until.map(|dt| dt.naive_utc());
        let email_verified_at_naive = request.email_verified_at.map(|dt| dt.naive_utc());

        sqlx::query(
            r#"
            INSERT INTO members (
                id, email, username, full_name, password_hash,
                status, membership_type_id, joined_at, bypass_dues,
                dues_paid_until, stripe_customer_id, stripe_subscription_id,
                email_verified_at, created_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&id_str)
        .bind(&request.email)
        .bind(&request.username)
        .bind(&request.full_name)
        .bind(&password_hash)
        .bind(status_str)
        .bind(&mt_id_str)
        .bind(joined_at_naive)
        .bind(0i32) // bypass_dues as integer (0 = false)
        .bind(dues_paid_until_naive)
        .bind(&request.stripe_customer_id)
        .bind(&request.stripe_subscription_id)
        .bind(email_verified_at_naive)
        .bind(now_naive)
        .bind(now_naive)
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;

        self.find_by_id(id)
            .await?
            .ok_or_else(|| AppError::Internal("Failed to retrieve created member".to_string()))
    }

    async fn find_by_id(&self, id: Uuid) -> Result<Option<Member>> {
        let id_str = id.to_string();
        let row = sqlx::query_as::<_, MemberRow>(
            r#"
            SELECT id, email, username, full_name, status, membership_type_id,
                   joined_at, expires_at, dues_paid_until, bypass_dues, is_admin, notes,
                   stripe_customer_id, stripe_subscription_id, billing_mode, email_verified_at,
                   dues_reminder_sent_at, discord_id, created_at, updated_at
            FROM members
            WHERE id = ?
            "#,
        )
        .bind(id_str)
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::Database)?;

        match row {
            Some(r) => Ok(Some(Self::row_to_member(r)?)),
            None => Ok(None),
        }
    }

    // Email and username match without regard to case (ASCII, via
    // COLLATE NOCASE), and migration 049 makes them unique the same way,
    // so a lookup can never be ambiguous. Stored values keep the case
    // they were entered with. Byte-exact matching locked members out of
    // valid accounts: `Mia@…` typed as `mia@…` was "unknown", including
    // on the password-reset path, which silently sent nothing.
    async fn find_by_email(&self, email: &str) -> Result<Option<Member>> {
        let row = sqlx::query_as::<_, MemberRow>(
            r#"
            SELECT id, email, username, full_name, status, membership_type_id,
                   joined_at, expires_at, dues_paid_until, bypass_dues, is_admin, notes,
                   stripe_customer_id, stripe_subscription_id, billing_mode, email_verified_at,
                   dues_reminder_sent_at, discord_id, created_at, updated_at
            FROM members
            WHERE email = ? COLLATE NOCASE
            "#,
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::Database)?;

        match row {
            Some(r) => Ok(Some(Self::row_to_member(r)?)),
            None => Ok(None),
        }
    }

    async fn hold_username(&self, username: &str, email: &str) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO signup_username_holds (username, email) VALUES (?, ?)")
            .bind(username)
            .bind(email)
            .execute(&self.pool)
            .await
            .map_err(AppError::Database)?;
        Ok(())
    }

    async fn username_held_for(&self, username: &str) -> Result<Option<String>> {
        sqlx::query_scalar("SELECT email FROM signup_username_holds WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
            .map_err(AppError::Database)
    }

    async fn find_by_username(&self, username: &str) -> Result<Option<Member>> {
        let row = sqlx::query_as::<_, MemberRow>(
            r#"
            SELECT id, email, username, full_name, status, membership_type_id,
                   joined_at, expires_at, dues_paid_until, bypass_dues, is_admin, notes,
                   stripe_customer_id, stripe_subscription_id, billing_mode, email_verified_at,
                   dues_reminder_sent_at, discord_id, created_at, updated_at
            FROM members
            WHERE username = ? COLLATE NOCASE
            "#,
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::Database)?;

        match row {
            Some(r) => Ok(Some(Self::row_to_member(r)?)),
            None => Ok(None),
        }
    }

    async fn list_with_discord_id(&self) -> Result<Vec<Member>> {
        let rows = sqlx::query_as::<_, MemberRow>(
            r#"
            SELECT id, email, username, full_name, status, membership_type_id,
                   joined_at, expires_at, dues_paid_until, bypass_dues, is_admin, notes,
                   stripe_customer_id, stripe_subscription_id, billing_mode, email_verified_at,
                   dues_reminder_sent_at, discord_id, created_at, updated_at
            FROM members
            WHERE discord_id IS NOT NULL AND discord_id != ''
            ORDER BY status, joined_at
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::Database)?;

        rows.into_iter().map(Self::row_to_member).collect()
    }

    async fn update(&self, id: Uuid, update: UpdateMemberRequest) -> Result<Member> {
        let existing = self
            .find_by_id(id)
            .await?
            .ok_or_else(|| AppError::NotFound("Member not found".to_string()))?;

        let now = Utc::now();

        let status_str = update.status.as_ref().unwrap_or(&existing.status).as_str();
        let membership_type_id = update
            .membership_type_id
            .unwrap_or(existing.membership_type_id);
        let mt_id_str = membership_type_id.to_string();

        let id_str = id.to_string();
        let now_naive = now.naive_utc();
        let expires_at_naive = update.expires_at.map(|dt| dt.naive_utc());
        let bypass_dues_int = update.bypass_dues.map(|b| if b { 1i32 } else { 0i32 });

        sqlx::query(
            r#"
            UPDATE members
            SET full_name = COALESCE(?, full_name),
                status = ?,
                membership_type_id = ?,
                expires_at = COALESCE(?, expires_at),
                bypass_dues = COALESCE(?, bypass_dues),
                notes = COALESCE(?, notes),
                updated_at = ?
            WHERE id = ?
            "#,
        )
        .bind(&update.full_name)
        .bind(status_str)
        .bind(&mt_id_str)
        .bind(expires_at_naive)
        .bind(bypass_dues_int)
        .bind(&update.notes)
        .bind(now_naive)
        .bind(&id_str)
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;

        self.find_by_id(id)
            .await?
            .ok_or_else(|| AppError::Internal("Failed to retrieve updated member".to_string()))
    }

    async fn set_admin(&self, id: Uuid, is_admin: bool) -> Result<Member> {
        let id_str = id.to_string();
        let now_naive = Utc::now().naive_utc();
        let flag = if is_admin { 1i32 } else { 0i32 };

        sqlx::query("UPDATE members SET is_admin = ?, updated_at = ? WHERE id = ?")
            .bind(flag)
            .bind(now_naive)
            .bind(&id_str)
            .execute(&self.pool)
            .await
            .map_err(AppError::Database)?;

        self.find_by_id(id)
            .await?
            .ok_or_else(|| AppError::NotFound("Member not found".to_string()))
    }

    async fn count_admins(&self) -> Result<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM members WHERE is_admin = 1")
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::Database)
    }

    async fn list_admins(&self) -> Result<Vec<Member>> {
        let rows = sqlx::query_as::<_, MemberRow>(
            r#"
            SELECT id, email, username, full_name, status, membership_type_id,
                   joined_at, expires_at, dues_paid_until, bypass_dues, is_admin, notes,
                   stripe_customer_id, stripe_subscription_id, billing_mode, email_verified_at,
                   dues_reminder_sent_at, discord_id, created_at, updated_at
            FROM members
            WHERE is_admin = 1
            ORDER BY created_at, id
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::Database)?;

        rows.into_iter().map(Self::row_to_member).collect()
    }

    async fn delete(&self, id: Uuid) -> Result<()> {
        let res = sqlx::query("DELETE FROM members WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(AppError::Database)?;
        if res.rows_affected() == 0 {
            return Err(AppError::NotFound("Member not found".to_string()));
        }
        Ok(())
    }

    async fn mark_email_verified(&self, id: Uuid) -> Result<bool> {
        let id_str = id.to_string();
        let now_naive = Utc::now().naive_utc();
        let result = sqlx::query(
            "UPDATE members SET email_verified_at = ?, updated_at = ? \
             WHERE id = ? AND email_verified_at IS NULL",
        )
        .bind(now_naive)
        .bind(now_naive)
        .bind(&id_str)
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(result.rows_affected() == 1)
    }

    async fn update_password_hash(&self, id: Uuid, password_hash: &str) -> Result<()> {
        let id_str = id.to_string();
        let now_naive = Utc::now().naive_utc();
        let mut tx = self.pool.begin().await.map_err(AppError::Database)?;
        sqlx::query("UPDATE members SET password_hash = ?, updated_at = ? WHERE id = ?")
            .bind(password_hash)
            .bind(now_naive)
            .bind(&id_str)
            .execute(&mut *tx)
            .await
            .map_err(AppError::Database)?;
        sqlx::query("DELETE FROM pending_logins WHERE member_id = ?")
            .bind(&id_str)
            .execute(&mut *tx)
            .await
            .map_err(AppError::Database)?;
        sqlx::query(
            "UPDATE email_change_requests SET consumed_at = CURRENT_TIMESTAMP \
             WHERE member_id = ? AND consumed_at IS NULL",
        )
        .bind(&id_str)
        .execute(&mut *tx)
        .await
        .map_err(AppError::Database)?;
        tx.commit().await.map_err(AppError::Database)?;
        Ok(())
    }

    async fn change_email(&self, id: Uuid, new_email: &str, verified: bool) -> Result<()> {
        let id_str = id.to_string();
        let now_naive = Utc::now().naive_utc();
        let mut tx = self.pool.begin().await.map_err(AppError::Database)?;
        let updated = sqlx::query(
            "UPDATE members SET email = ?, email_verified_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(new_email)
        .bind(verified.then_some(now_naive))
        .bind(now_naive)
        .bind(&id_str)
        .execute(&mut *tx)
        .await
        .map_err(|e| match e.as_database_error() {
            Some(db) if db.is_unique_violation() => {
                AppError::Conflict("That email address is already in use".to_string())
            }
            _ => AppError::Database(e),
        })?;
        if updated.rows_affected() == 0 {
            return Err(AppError::NotFound("Member not found".to_string()));
        }
        for table in [
            "password_reset_tokens",
            "email_verification_tokens",
            "email_change_requests",
        ] {
            let sql = format!(
                "UPDATE {table} SET consumed_at = CURRENT_TIMESTAMP \
                 WHERE member_id = ? AND consumed_at IS NULL"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&id_str)
                .execute(&mut *tx)
                .await
                .map_err(AppError::Database)?;
        }
        tx.commit().await.map_err(AppError::Database)?;
        Ok(())
    }

    async fn update_discord_id(&self, id: Uuid, discord_id: Option<&str>) -> Result<()> {
        let id_str = id.to_string();
        let now_naive = Utc::now().naive_utc();
        sqlx::query("UPDATE members SET discord_id = ?, updated_at = ? WHERE id = ?")
            .bind(discord_id)
            .bind(now_naive)
            .bind(&id_str)
            .execute(&self.pool)
            .await
            .map_err(AppError::Database)?;
        Ok(())
    }

    async fn set_dues_paid_until_with_revival(
        &self,
        id: Uuid,
        new_dues_paid_until: chrono::DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE members \
             SET dues_paid_until = ?, \
                 status = CASE WHEN status = 'Expired' THEN 'Active' ELSE status END, \
                 dues_reminder_sent_at = NULL, \
                 updated_at = CURRENT_TIMESTAMP \
             WHERE id = ?",
        )
        .bind(new_dues_paid_until)
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(())
    }

    async fn expire_dues_now(&self, id: Uuid) -> Result<()> {
        let yesterday = Utc::now() - chrono::Duration::days(1);
        sqlx::query(
            "UPDATE members \
             SET dues_paid_until = ?, \
                 status = CASE WHEN status = 'Active' THEN 'Expired' ELSE status END, \
                 updated_at = CURRENT_TIMESTAMP \
             WHERE id = ?",
        )
        .bind(yesterday)
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(())
    }

    async fn set_dues_reminder_sent(&self, id: Uuid) -> Result<()> {
        sqlx::query(
            "UPDATE members \
             SET dues_reminder_sent_at = CURRENT_TIMESTAMP, \
                 updated_at = CURRENT_TIMESTAMP \
             WHERE id = ?",
        )
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(())
    }

    async fn set_billing_mode(
        &self,
        id: Uuid,
        mode: BillingMode,
        stripe_subscription_id: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE members \
             SET billing_mode = ?, \
                 stripe_subscription_id = ?, \
                 updated_at = CURRENT_TIMESTAMP \
             WHERE id = ?",
        )
        .bind(mode.as_str())
        .bind(stripe_subscription_id)
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(())
    }

    async fn set_stripe_customer_id(&self, id: Uuid, customer_id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE members \
             SET stripe_customer_id = ?, updated_at = CURRENT_TIMESTAMP \
             WHERE id = ?",
        )
        .bind(customer_id)
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(AppError::Database)?;
        Ok(())
    }

    async fn find_by_stripe_customer_id(&self, customer_id: &str) -> Result<Option<Member>> {
        let row = sqlx::query_as::<_, MemberRow>(
            "SELECT id, email, username, full_name, status, membership_type_id, \
                    joined_at, expires_at, dues_paid_until, \
                    bypass_dues, is_admin, notes, stripe_customer_id, \
                    stripe_subscription_id, billing_mode, email_verified_at, \
                    dues_reminder_sent_at, discord_id, created_at, updated_at \
             FROM members WHERE stripe_customer_id = ?",
        )
        .bind(customer_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(AppError::Database)?;

        match row {
            Some(r) => Ok(Some(Self::row_to_member(r)?)),
            None => Ok(None),
        }
    }

    async fn list_with_stripe_customer_id(&self) -> Result<Vec<Member>> {
        let rows = sqlx::query_as::<_, MemberRow>(
            "SELECT id, email, username, full_name, status, membership_type_id, \
                    joined_at, expires_at, dues_paid_until, \
                    bypass_dues, is_admin, notes, stripe_customer_id, \
                    stripe_subscription_id, billing_mode, email_verified_at, \
                    dues_reminder_sent_at, discord_id, created_at, updated_at \
             FROM members WHERE stripe_customer_id IS NOT NULL AND stripe_customer_id != '' \
             ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(AppError::Database)?;

        rows.into_iter().map(Self::row_to_member).collect()
    }

    async fn count_by_billing_mode(&self, mode: BillingMode) -> Result<i64> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM members WHERE billing_mode = ?")
            .bind(mode.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::Database)?;
        Ok(count)
    }

    async fn list_ids_by_billing_mode(&self, mode: BillingMode) -> Result<Vec<Uuid>> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT id FROM members WHERE billing_mode = ?")
            .bind(mode.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(AppError::Database)?;

        rows.into_iter()
            .map(|(id_str,)| {
                Uuid::parse_str(&id_str)
                    .map_err(|e| AppError::Internal(format!("Invalid uuid {}: {}", id_str, e)))
            })
            .collect()
    }

    async fn search(&self, query: MemberQuery) -> Result<(Vec<Member>, i64)> {
        // Build WHERE clause + bound params from the typed query.
        // Sort field/direction map to constant strings (no injection
        // risk); user-provided values (search, status, type) bind.
        let (where_sql, binds) = build_member_filter(&query, MemberQueryScope::Search);
        let order_sql = build_member_order_by(&query, MemberQueryScope::Search);

        let select_sql = format!(
            "SELECT id, email, username, full_name, status, membership_type_id, \
                    joined_at, expires_at, dues_paid_until, bypass_dues, is_admin, notes, \
                    stripe_customer_id, stripe_subscription_id, billing_mode, email_verified_at, \
                    dues_reminder_sent_at, discord_id, created_at, updated_at \
             FROM members{} \
             ORDER BY {} \
             LIMIT ? OFFSET ?",
            where_sql, order_sql,
        );
        let count_sql = format!("SELECT COUNT(*) FROM members{}", where_sql);

        // Bind WHERE params first (used by both queries), then LIMIT/OFFSET.
        let mut rows_q = sqlx::query_as::<_, MemberRow>(sqlx::AssertSqlSafe(select_sql));
        let mut count_q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(count_sql));
        for b in &binds {
            rows_q = rows_q.bind(b);
            count_q = count_q.bind(b);
        }
        rows_q = rows_q.bind(query.limit).bind(query.offset);

        let rows = rows_q
            .fetch_all(&self.pool)
            .await
            .map_err(AppError::Database)?;
        let total: i64 = count_q
            .fetch_one(&self.pool)
            .await
            .map_err(AppError::Database)?;

        let members = rows
            .into_iter()
            .map(Self::row_to_member)
            .collect::<Result<Vec<_>>>()?;
        Ok((members, total))
    }

    async fn export_rows(&self, query: MemberQuery) -> Result<Vec<MemberExportRow>> {
        let (where_sql, binds) = build_member_filter(&query, MemberQueryScope::Export);
        let order_sql = build_member_order_by(&query, MemberQueryScope::Export);

        let select_sql = format!(
            "SELECT m.id, m.email, m.username, m.full_name, m.status, \
                    COALESCE(mt.name, '') AS membership_type, \
                    m.joined_at, m.dues_paid_until, m.is_admin, m.bypass_dues, \
                    m.discord_id, m.email_verified_at, m.notes \
             FROM members m \
             LEFT JOIN membership_types mt ON mt.id = m.membership_type_id{} \
             ORDER BY {}",
            where_sql, order_sql,
        );

        let mut q = sqlx::query_as::<_, ExportRow>(sqlx::AssertSqlSafe(select_sql));
        for b in &binds {
            q = q.bind(b);
        }

        let rows = q.fetch_all(&self.pool).await.map_err(AppError::Database)?;
        rows.into_iter()
            .map(|r| {
                Ok(MemberExportRow {
                    id: Uuid::parse_str(&r.id).map_err(|e| AppError::Internal(e.to_string()))?,
                    email: r.email,
                    username: r.username,
                    full_name: r.full_name,
                    status: Self::parse_member_status(&r.status)?,
                    membership_type: r.membership_type,
                    joined_at: DateTime::from_naive_utc_and_offset(r.joined_at, Utc),
                    dues_paid_until: r
                        .dues_paid_until
                        .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
                    is_admin: r.is_admin != 0,
                    bypass_dues: r.bypass_dues != 0,
                    discord_id: r.discord_id,
                    email_verified_at: r
                        .email_verified_at
                        .map(|dt| DateTime::from_naive_utc_and_offset(dt, Utc)),
                    notes: r.notes,
                })
            })
            .collect()
    }
}

/// Column qualification for the shared member filter/sort builders.
/// `search` queries `members` directly with bare columns; `export_rows`
/// aliases it `m` and `LEFT JOIN`s `membership_types mt`, so its columns
/// are `m.`-qualified and the membership-type sort uses the joined name.
#[derive(Clone, Copy)]
enum MemberQueryScope {
    Search,
    Export,
}

impl MemberQueryScope {
    /// Column-name prefix for the queried `members` table.
    fn prefix(self) -> &'static str {
        match self {
            MemberQueryScope::Search => "",
            MemberQueryScope::Export => "m.",
        }
    }
}

/// Build the shared `WHERE` fragment + the ordered bound values for a
/// member filter. Columns are qualified per `scope`. The returned values
/// are in bind order: the search pattern (repeated for the three `LIKE`
/// columns), then status, then membership type. Sort keys never reach
/// this path, so no user input is interpolated into the SQL.
fn build_member_filter(query: &MemberQuery, scope: MemberQueryScope) -> (String, Vec<String>) {
    let col = scope.prefix();
    let search_pat = query
        .search
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{}%", s.to_lowercase()));
    let status_str = query.status.as_ref().map(|s| s.as_str().to_string());
    let mtype_id_str = query.membership_type_id.map(|id| id.to_string());

    let mut where_clauses: Vec<String> = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    if let Some(pat) = search_pat {
        where_clauses.push(format!(
            "(LOWER({col}full_name) LIKE ? OR LOWER({col}email) LIKE ? OR LOWER({col}username) LIKE ?)"
        ));
        binds.push(pat.clone());
        binds.push(pat.clone());
        binds.push(pat);
    }
    if let Some(s) = status_str {
        where_clauses.push(format!("{col}status = ?"));
        binds.push(s);
    }
    if let Some(t) = mtype_id_str {
        where_clauses.push(format!("{col}membership_type_id = ?"));
        binds.push(t);
    }
    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_clauses.join(" AND "))
    };
    (where_sql, binds)
}

/// Build the `ORDER BY` fragment for a member filter, qualified per
/// `scope`. NULL `dues_paid_until` sorts to the bottom regardless of
/// direction (admins want "set" rows above "not set" rows when sorting
/// by that column). Sort field/direction map to constant strings (no
/// user input), preserving the injection-safety of the sort path.
fn build_member_order_by(query: &MemberQuery, scope: MemberQueryScope) -> String {
    let col = scope.prefix();
    let order_dir = match query.order {
        SortOrder::Asc => "ASC",
        SortOrder::Desc => "DESC",
    };
    match query.sort {
        MemberSortField::Name => format!("LOWER({col}full_name) {order_dir}"),
        MemberSortField::Status => format!("{col}status {order_dir}"),
        MemberSortField::MembershipType => match scope {
            MemberQueryScope::Search => format!("{col}membership_type_id {order_dir}"),
            MemberQueryScope::Export => format!("LOWER(mt.name) {order_dir}"),
        },
        MemberSortField::Joined => format!("{col}joined_at {order_dir}"),
        MemberSortField::DuesPaidUntil => {
            format!("{col}dues_paid_until IS NULL, {col}dues_paid_until {order_dir}")
        }
    }
}

#[derive(FromRow)]
struct ExportRow {
    id: String,
    email: String,
    username: String,
    full_name: String,
    status: String,
    membership_type: String,
    joined_at: NaiveDateTime,
    dues_paid_until: Option<NaiveDateTime>,
    is_admin: i32,
    bypass_dues: i32,
    discord_id: Option<String>,
    email_verified_at: Option<NaiveDateTime>,
    notes: Option<String>,
}
