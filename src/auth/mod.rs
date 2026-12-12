use argon2::password_hash::{rand_core::OsRng, SaltString};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use chrono::{Duration, Utc};
use cookie::{Cookie, SameSite};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::{
    domain::Member,
    error::{AppError, Result},
};

pub mod csrf;
pub mod email_change;
pub mod email_tokens;
pub mod pending_login;
pub mod recovery_codes;
pub mod secret_crypto;
pub mod session;
pub mod tokens;
pub mod totp;

pub use csrf::CsrfService;
pub use pending_login::PendingLoginService;
pub use secret_crypto::SecretCrypto;
use session::{Session, SessionStore};
pub use totp::TotpService;

pub struct AuthService {
    session_store: SessionStore,
}

impl AuthService {
    pub fn new(pool: SqlitePool, _secret: String) -> Self {
        // Note: secret parameter kept for API compatibility but not used.
        // Session security relies on cryptographically random tokens stored server-side,
        // not on signed tokens, so a signing secret isn't needed.
        Self {
            session_store: SessionStore::new(pool),
        }
    }

    pub async fn verify_password(password: &str, hash: &str) -> Result<bool> {
        let parsed_hash = PasswordHash::new(hash)
            .map_err(|e| AppError::Internal(format!("Invalid password hash: {}", e)))?;

        let argon2 = Argon2::default();

        Ok(argon2
            .verify_password(password.as_bytes(), &parsed_hash)
            .is_ok())
    }

    /// Run a full Argon2 hash so the caller's latency is
    /// indistinguishable from a real password check. Call this when
    /// the looked-up user does not exist to prevent timing-based
    /// username enumeration.
    pub async fn verify_dummy(password: &str) {
        // Hash (not verify) the password — this exercises the same Argon2
        // work factor as a real login attempt. We discard the result.
        let _ = Self::hash_password(password).await;
    }

    /// Hash a password using Argon2. Used in tests and member creation.
    #[allow(dead_code)]
    pub async fn hash_password(password: &str) -> Result<String> {
        let salt = SaltString::generate(&mut OsRng);
        let argon2 = Argon2::default();

        let password_hash = argon2
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| AppError::Internal(format!("Password hashing failed: {}", e)))?;

        Ok(password_hash.to_string())
    }

    pub async fn create_session(
        &self,
        member_id: Uuid,
        duration_hours: i64,
    ) -> Result<(Session, String)> {
        let token = tokens::generate_token();
        let expires_at = Utc::now() + Duration::hours(duration_hours);

        let session = self
            .session_store
            .create(member_id, &token, expires_at)
            .await?;

        Ok((session, token))
    }

    pub async fn validate_session(&self, token: &str) -> Result<Option<Session>> {
        self.session_store.find_by_token(token).await
    }

    pub async fn invalidate_session(&self, token: &str) -> Result<()> {
        self.session_store.delete_by_token(token).await
    }

    /// Invalidate ALL sessions for a given member. Call this on login (to
    /// prevent session-fixation), on privilege change (admin promotion /
    /// demotion), and on account status changes (suspend / expire) to
    /// force re-authentication with fresh permissions.
    ///
    /// The `auth.sessions_invalidated` event is emitted here rather than
    /// at the call sites: every sweep — login, password change, reset,
    /// admin status change — funnels through this method, so a caller
    /// cannot add a sweep that goes unrecorded. The caller's IP isn't
    /// known at this depth; the member id is what an operator needs to
    /// answer "why was I logged out".
    pub async fn invalidate_all_sessions(&self, member_id: Uuid) -> Result<()> {
        let result = self.session_store.delete_by_member(member_id).await;
        if result.is_ok() {
            crate::util::auth_log::ok(
                "auth.sessions_invalidated",
                Some(member_id),
                None,
                None,
                None,
            );
        }
        result
    }

    pub async fn cleanup_expired_sessions(&self) -> Result<u64> {
        self.session_store.cleanup_expired().await
    }

    pub fn create_session_cookie(&self, token: &str, secure: bool) -> Cookie<'static> {
        Cookie::build(("session", token.to_string()))
            .path("/")
            .same_site(SameSite::Lax)
            .http_only(true)
            .secure(secure)
            .max_age(cookie::time::Duration::hours(24))
            .build()
    }

    pub fn create_logout_cookie() -> Cookie<'static> {
        Cookie::build(("session", ""))
            .path("/")
            .same_site(SameSite::Lax)
            .http_only(true)
            .max_age(cookie::time::Duration::seconds(0))
            .build()
    }
}

/// The password-policy rule a submitted password failed.
///
/// A named rule rather than a bare message so `auth.password_rejected`
/// can carry a stable machine-filterable `reason` — deriving one by
/// matching on the user-facing message would silently break the day
/// someone rewords it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordRule {
    /// Carries the submitted UTF-8 byte length so the message can report
    /// it. The length lives on the variant rather than being passed to
    /// `message()` because two of the four call sites have more than one
    /// password in scope, and a caller measuring the wrong one would
    /// reproduce exactly the "the number doesn't match what I typed"
    /// confusion this rule exists to remove.
    TooShort {
        bytes: usize,
    },
    TooLong {
        bytes: usize,
    },
    NoUppercase,
    NoLowercase,
    NoDigit,
}

/// The password bounds, in UTF-8 bytes. Bytes, not characters: the upper
/// bound exists to cap what Argon2's Blake2b pre-hash chews through, and
/// that cost scales with bytes. Named so the check and the message it
/// produces cannot drift apart — describing this byte bound as a
/// character bound is the defect a46 fixes.
pub const MIN_PASSWORD_BYTES: usize = 10;
pub const MAX_PASSWORD_BYTES: usize = 128;

impl PasswordRule {
    /// The message shown to the person who typed the password.
    ///
    /// A length failure states the bound AND what was submitted: a
    /// 60-emoji password is 240 bytes, and being told only "at most 128"
    /// leaves the user guessing which of their 60 characters were the
    /// expensive ones.
    pub fn message(self) -> String {
        match self {
            Self::TooShort { bytes } => {
                format!("Password must be at least {MIN_PASSWORD_BYTES} bytes (yours is {bytes})")
            }
            Self::TooLong { bytes } => {
                format!("Password must be at most {MAX_PASSWORD_BYTES} bytes (yours is {bytes})")
            }
            Self::NoUppercase => "Password must contain at least one uppercase letter".to_string(),
            Self::NoLowercase => "Password must contain at least one lowercase letter".to_string(),
            Self::NoDigit => "Password must contain at least one number".to_string(),
        }
    }

    /// The `reason` field value in the log.
    pub fn slug(self) -> &'static str {
        match self {
            Self::TooShort { .. } => "too_short",
            Self::TooLong { .. } => "too_long",
            Self::NoUppercase => "no_uppercase",
            Self::NoLowercase => "no_lowercase",
            Self::NoDigit => "no_digit",
        }
    }
}

/// Validate password complexity. Returns `Ok(())` if the password meets
/// requirements, or the rule it failed.
pub fn validate_password(password: &str) -> std::result::Result<(), PasswordRule> {
    // `str::len()` is the UTF-8 byte length, which is the quantity both
    // bounds are denominated in. Do not swap it for `chars().count()`.
    let bytes = password.len();
    if bytes < MIN_PASSWORD_BYTES {
        return Err(PasswordRule::TooShort { bytes });
    }
    // Upper bound guards against Argon2 CPU-amplification DoS: the Blake2b
    // pre-hash cost scales with input length, so an unauthenticated caller
    // must not be able to force hashing of an oversized password. The
    // oversized value is refused outright, never truncated to fit — a
    // stored prefix of what the user typed is an account they can't log
    // into and can't diagnose.
    if bytes > MAX_PASSWORD_BYTES {
        return Err(PasswordRule::TooLong { bytes });
    }
    if !password.chars().any(|c| c.is_ascii_uppercase()) {
        return Err(PasswordRule::NoUppercase);
    }
    if !password.chars().any(|c| c.is_ascii_lowercase()) {
        return Err(PasswordRule::NoLowercase);
    }
    if !password.chars().any(|c| c.is_ascii_digit()) {
        return Err(PasswordRule::NoDigit);
    }
    Ok(())
}

/// Validate a submitted password and emit `auth.password_rejected` on
/// failure. Every `validate_password` call site on a request path goes
/// through this so the rejection can't be silently dropped; the event is
/// log-only (its volume is attacker-controlled, so no `audit_logs` row).
pub fn validate_password_logged(
    password: &str,
    member_id: Option<Uuid>,
    ip: Option<std::net::IpAddr>,
) -> std::result::Result<(), PasswordRule> {
    if let Err(rule) = validate_password(password) {
        crate::util::auth_log::password_rejected(rule.slug(), password.len(), member_id, ip);
        return Err(rule);
    }
    Ok(())
}

/// The member id and password hash for an email, or `None` if no member
/// has that address.
///
/// The id comes back alongside the hash because the row is already being
/// read: `/auth/login` verifies the password before it loads the member,
/// so without the id here its `bad_password` denial could not name who it
/// was for — and re-querying to find out would add a round-trip on the
/// one path an attacker controls the volume of.
pub async fn get_password_hash(pool: &SqlitePool, email: &str) -> Result<Option<(Uuid, String)>> {
    let result = sqlx::query_as::<_, (String, String)>(
        // Case-insensitive, like every member-identifier lookup — see
        // `SqliteMemberRepository::find_by_email`.
        "SELECT id, password_hash FROM members WHERE email = ? COLLATE NOCASE",
    )
    .bind(email)
    .fetch_optional(pool)
    .await?;

    result
        .map(|(id, hash)| {
            Uuid::parse_str(&id)
                .map(|id| (id, hash))
                .map_err(|e| AppError::Internal(e.to_string()))
        })
        .transpose()
}

pub async fn get_member_by_email(pool: &SqlitePool, email: &str) -> Result<Option<Member>> {
    use crate::repository::{MemberRepository, SqliteMemberRepository};

    let repo = SqliteMemberRepository::new(pool.clone());
    repo.find_by_email(email).await
}

#[cfg(test)]
mod tests {
    use super::{validate_password, PasswordRule};

    // A valid complexity prefix ("Aa1") padded with lowercase 'a' to `len`.
    fn valid_of_len(len: usize) -> String {
        let mut s = String::from("Aa1");
        s.push_str(&"a".repeat(len - s.len()));
        s
    }

    #[test]
    fn accepts_128_rejects_129() {
        assert!(validate_password(&valid_of_len(128)).is_ok());
        assert_eq!(
            validate_password(&valid_of_len(129)),
            Err(PasswordRule::TooLong { bytes: 129 })
        );
    }

    #[test]
    fn rejects_multi_kilobyte_password() {
        // Argon2 DoS guard: an oversized input is rejected before hashing.
        assert_eq!(
            validate_password(&valid_of_len(10_000)),
            Err(PasswordRule::TooLong { bytes: 10_000 })
        );
    }

    #[test]
    fn a_multi_byte_password_is_measured_and_described_in_bytes() {
        // 60 emoji = 240 UTF-8 bytes. The old message told this user they
        // had exceeded "128 characters" when they typed 60, which reads as
        // the system malfunctioning.
        let emoji = format!("Aa1{}", "\u{1F600}".repeat(60));
        assert_eq!(emoji.chars().count(), 63);
        assert_eq!(emoji.len(), 243);

        let err = validate_password(&emoji).unwrap_err();
        assert_eq!(err, PasswordRule::TooLong { bytes: 243 });

        let message = err.message();
        assert!(message.contains("128 bytes"), "{message}");
        assert!(message.contains("243"), "{message}");
        assert!(
            !message.contains("characters"),
            "the bound is bytes; saying characters is the defect: {message}"
        );
    }

    #[test]
    fn length_messages_state_the_bound_and_the_submission() {
        let short = validate_password("Aa1").unwrap_err().message();
        assert!(short.contains("10 bytes"), "{short}");
        assert!(short.contains('3'), "{short}");
        assert!(!short.contains("characters"), "{short}");

        let long = validate_password(&valid_of_len(200)).unwrap_err().message();
        assert!(long.contains("128 bytes"), "{long}");
        assert!(long.contains("200"), "{long}");
    }

    #[test]
    fn each_rule_has_a_distinct_log_slug_and_message() {
        // The whole point of the enum: an operator filtering on `reason`
        // can tell the five rejections apart.
        let all = [
            PasswordRule::TooShort { bytes: 3 },
            PasswordRule::TooLong { bytes: 300 },
            PasswordRule::NoUppercase,
            PasswordRule::NoLowercase,
            PasswordRule::NoDigit,
        ];
        let slugs: std::collections::HashSet<_> = all.iter().map(|r| r.slug()).collect();
        assert_eq!(slugs.len(), all.len());

        assert_eq!(
            validate_password("Aa1").unwrap_err(),
            PasswordRule::TooShort { bytes: 3 }
        );
        assert_eq!(
            validate_password("aa1aa1aa1aa1").unwrap_err(),
            PasswordRule::NoUppercase
        );
        assert_eq!(
            validate_password("AA1AA1AA1AA1").unwrap_err(),
            PasswordRule::NoLowercase
        );
        assert_eq!(
            validate_password("AaAaAaAaAaAa").unwrap_err(),
            PasswordRule::NoDigit
        );
    }
}
