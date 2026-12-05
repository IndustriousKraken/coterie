use axum::http::{header, HeaderMap, Uri};
use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct Settings {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub auth: AuthConfig,
    #[serde(default)]
    pub stripe: StripeConfig,
    #[serde(default)]
    pub integrations: IntegrationConfig,
    #[serde(default)]
    pub seed: SeedConfig,
}

// Email configuration lives in the database (app_settings table) so
// admins can edit it through the portal UI. The types below describe
// the shape the SmtpSender expects; they're populated from the DB by
// the DynamicSender on each send.

/// `(scheme, host, port)` of an origin or URL, lower-cased and with the
/// scheme's default port filled in, so `https://Example.org` and
/// `https://example.org:443/` compare equal.
fn parse_origin(value: &str) -> Option<(String, String, u16)> {
    let uri: Uri = value.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let port = uri.port_u16().or(match scheme.as_str() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    })?;
    Some((scheme, uri.host()?.to_ascii_lowercase(), port))
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub base_url: String,
    /// Base directory for all persistent data (database, uploads, etc.)
    /// Defaults to "./data". In containers, mount a volume here.
    #[serde(default = "default_data_dir")]
    pub data_dir: String,
    /// Directory for uploaded files. Defaults to "{data_dir}/uploads"
    pub uploads_dir: Option<String>,
    /// Force the Secure flag on session cookies. When None, inferred from
    /// base_url: https:// → true, anything else → false. Override to `true`
    /// when Coterie sits behind a TLS-terminating reverse proxy that
    /// presents itself as http:// internally.
    pub secure_cookies: Option<bool>,
    /// Allowed CORS origins for the public API (comma-separated).
    /// Example: "https://yoursite.com,https://www.yoursite.com"
    /// If empty or omitted, only same-origin requests are allowed.
    #[serde(default)]
    pub cors_origins: Option<String>,
    /// Whether to trust X-Forwarded-For / X-Real-Ip headers for client IP
    /// detection. When unset, defaults to whatever cookies_are_secure()
    /// returns — i.e. trust the headers when deployed over TLS (assumed
    /// to be behind a reverse proxy) but not during local HTTP dev.
    /// Set to false explicitly if this server faces untrusted clients
    /// directly, to prevent IP spoofing.
    pub trust_forwarded_for: Option<bool>,
}

impl ServerConfig {
    /// Get the uploads directory, defaulting to {data_dir}/uploads
    pub fn uploads_path(&self) -> String {
        self.uploads_dir
            .clone()
            .unwrap_or_else(|| format!("{}/uploads", self.data_dir))
    }

    /// Root for uploads that must NEVER be reachable by the public
    /// `GET /uploads/:filename` route (today: submission attachments).
    /// No static or public route is mounted here, so the public handler
    /// is structurally incapable of reading these files rather than
    /// merely instructed not to.
    ///
    /// Data-dir-relative on purpose — it rides along with the same
    /// backup/restore rule as the database, with no separate step to
    /// forget.
    // ponytail: no `private_uploads_dir` override. Add one only if an
    // operator actually needs it on a separate volume.
    pub fn private_uploads_path(&self) -> String {
        format!("{}/private-uploads", self.data_dir)
    }

    /// Whether a request may have been sent by a page of this site,
    /// judged by its `Origin` header, or by `Referer` when there is no
    /// `Origin`. The login handlers call this: they are CSRF-exempt (no
    /// session exists to bind a token to), and this is what stops
    /// another site from posting to them.
    ///
    /// Accepted: neither header (curl, native clients — a browser
    /// always sends `Origin` on a cross-site POST); the origin of
    /// `base_url`; and an origin naming the same host and port the
    /// request was addressed to (`Host`), which is what a development
    /// server reached under another name than `base_url` looks like.
    /// With `allow_cors_origins`, an entry of `cors_origins` as well —
    /// the JSON surface is deliberately callable from those.
    /// Refused: everything else, including `Origin: null`.
    pub fn accepts_origin(&self, headers: &HeaderMap, allow_cors_origins: bool) -> bool {
        let Some(origin) = headers
            .get(header::ORIGIN)
            .or_else(|| headers.get(header::REFERER))
        else {
            return true;
        };
        let Some(origin) = origin.to_str().ok().and_then(parse_origin) else {
            return false;
        };
        if parse_origin(&self.base_url).as_ref() == Some(&origin) {
            return true;
        }
        if allow_cors_origins
            && self
                .cors_origins
                .as_deref()
                .unwrap_or("")
                .split(',')
                .filter_map(|allowed| parse_origin(allowed.trim()))
                .any(|allowed| allowed == origin)
        {
            return true;
        }
        headers
            .get(header::HOST)
            .and_then(|host| host.to_str().ok())
            .and_then(|host| parse_origin(&format!("{}://{}", origin.0, host)))
            .is_some_and(|addressed| addressed == origin)
    }

    pub fn cookies_are_secure(&self) -> bool {
        self.secure_cookies
            .unwrap_or_else(|| self.base_url.starts_with("https://"))
    }

    /// Whether to trust X-Forwarded-For / X-Real-Ip headers for client IP
    /// detection. Defaults to the same logic as `cookies_are_secure` —
    /// a TLS-terminated deployment is assumed to be behind a trusted proxy.
    pub fn trust_forwarded_for(&self) -> bool {
        self.trust_forwarded_for
            .unwrap_or_else(|| self.cookies_are_secure())
    }

    /// Log, once at startup, how forwarded headers and the session-cookie
    /// `Secure` flag actually resolved — and *how* each was resolved.
    ///
    /// Both values are inferred from the base URL's scheme when unset.
    /// That is a reasonable default and a silent coupling: changing the
    /// scheme, or terminating TLS differently, flips rate limiting from
    /// per-IP to global with nothing else visibly changing. Reporting the
    /// provenance ("inferred" vs "explicitly configured") is what makes
    /// that coupling auditable before it moves.
    pub fn log_resolved_modes(&self) {
        // `provenance` reads off which `Option` was set, so it stays
        // truthful if the inference rule itself is ever changed.
        let provenance = |explicit: Option<bool>| match explicit {
            Some(_) => "explicitly configured",
            None => "inferred from base URL scheme",
        };

        let trust = self.trust_forwarded_for();
        tracing::info!(
            "Client IP: X-Forwarded-For / X-Real-Ip {} ({})",
            if trust { "TRUSTED" } else { "ignored" },
            provenance(self.trust_forwarded_for),
        );
        tracing::info!(
            "Secure cookies: {} ({})",
            self.cookies_are_secure(),
            provenance(self.secure_cookies),
        );

        // We don't read ConnectInfo, so with forwarded headers untrusted
        // every caller resolves to the 127.0.0.1 placeholder. The symptom
        // is indistinguishable from correct behaviour — scattered "too
        // many requests" reports from members who barely tried — so say
        // it out loud rather than leaving it to be inferred.
        if !trust {
            tracing::warn!(
                "Per-IP rate limiting has collapsed to a SINGLE SHARED BUCKET: forwarded \
                 headers are not trusted and no peer address is available, so every caller \
                 keys on 127.0.0.1. A handful of failed logins anywhere will lock out \
                 everyone. Set COTERIE__SERVER__TRUST_FORWARDED_FOR=true if a trusted \
                 reverse proxy sets X-Forwarded-For."
            );
        }
    }
}

fn default_data_dir() -> String {
    // Check locations in order of preference:
    // 1. /var/lib/coterie - standard Linux service location (if it exists)
    // 2. /data - container convention (if in container)
    // 3. ./data - local development fallback

    let var_lib = std::path::Path::new("/var/lib/coterie");
    if var_lib.exists() {
        return "/var/lib/coterie".to_string();
    }

    if std::path::Path::new("/.dockerenv").exists() || std::env::var("CONTAINER").is_ok() {
        return "/data".to_string();
    }

    "./data".to_string()
}

#[derive(Debug, Deserialize, Clone)]
pub struct DatabaseConfig {
    pub url: String,
    pub max_connections: u32,
}

#[derive(Debug, Deserialize, Clone)]
pub struct AuthConfig {
    pub session_secret: String,
    pub session_duration_hours: i64,
    pub totp_issuer: String,
}

/// What `openssl rand -hex 16` yields; anything shorter is guessable
/// enough to be worth a warning.
pub const MIN_SESSION_SECRET_BYTES: usize = 32;

/// The `session_secret` values the repository itself ships: in
/// `.env.example`, `deploy/.env.staging`, `config.toml` and the deploy
/// guides. Each is public, and the secret keys the CSRF MAC and the
/// encryption of every stored credential (TOTP seeds, SMTP password,
/// Stripe keys), so a server running on one of them has no secret.
const PLACEHOLDER_SESSION_SECRETS: &[&str] = &[
    "replace-with-a-long-random-string",
    "CHANGE_ME_GENERATE_A_RANDOM_STRING",
    "change-me-in-production-please-use-something-secure",
    "<paste the openssl rand output>",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSecretStrength {
    Ok,
    /// Not a known placeholder, but under [`MIN_SESSION_SECRET_BYTES`].
    Short {
        bytes: usize,
    },
    /// One of the example values. The server must not start.
    Placeholder,
}

impl AuthConfig {
    /// Classify the configured secret. Surrounding whitespace and case
    /// are ignored when matching placeholders, so a copy that was
    /// retyped or quoted differently is still caught.
    pub fn session_secret_strength(&self) -> SessionSecretStrength {
        let secret = self.session_secret.trim();
        if PLACEHOLDER_SESSION_SECRETS
            .iter()
            .any(|placeholder| placeholder.eq_ignore_ascii_case(secret))
        {
            return SessionSecretStrength::Placeholder;
        }
        if secret.len() < MIN_SESSION_SECRET_BYTES {
            return SessionSecretStrength::Short {
                bytes: secret.len(),
            };
        }
        SessionSecretStrength::Ok
    }
}

// Bot-challenge config now lives in DB-backed `app_settings` (category
// `bot_challenge`), read at request time by `DynamicBotChallengeVerifier`.
// See migration 041 and `service::settings_service::get_bot_challenge_config`.

#[derive(Debug, Deserialize, Clone, Default)]
pub struct StripeConfig {
    pub publishable_key: Option<String>,
    pub secret_key: Option<String>,
    pub webhook_secret: Option<String>,
    #[serde(default)]
    pub enabled: bool,
}

/// Treat a blank or whitespace-only configured secret as absent. The
/// shipped `config.toml` sets `webhook_secret = ""` and an unset
/// `COTERIE__STRIPE__WEBHOOK_SECRET=` override also deserializes to
/// `Some("")`; without this, an empty webhook secret would be used as a
/// zero-length HMAC-SHA256 key, which any unauthenticated caller can
/// forge a valid `Stripe-Signature` against. Normalizing to `None` makes
/// the wiring treat it as unconfigured (dispatcher not built → 503).
pub fn nonblank(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct IntegrationConfig {
    pub discord: Option<DiscordConfig>,
    pub unifi: Option<UnifiConfig>,
}

// `#[serde(default)]` at the container level so a PARTIAL table — e.g. the
// provisioning wizard writes only `…DISCORD__ENABLED=false` for a disabled
// integration — deserializes with the remaining fields defaulting to empty,
// instead of failing `Settings::new()` on the first missing field. The
// integration is gated on `enabled`, so empty credentials never get used.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(default)]
pub struct DiscordConfig {
    pub enabled: bool,
    pub bot_token: String,
    pub guild_id: String,
    pub member_role_id: String,
    pub expired_role_id: String,
}

#[derive(Debug, Deserialize, Clone, Default)]
#[serde(default)]
pub struct UnifiConfig {
    pub enabled: bool,
    pub controller_url: String,
    pub username: String,
    pub password: String,
    pub site_id: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SeedConfig {
    pub admin: AdminSeedConfig,
    pub test_users: Vec<TestUserConfig>,
    pub membership_types: Vec<MembershipTypeSeedConfig>,
}

#[derive(Debug, Deserialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EmailMode {
    /// Emails are written to tracing logs only. Safe default for dev and
    /// tests — no SMTP credentials required. The actual email body shows
    /// up in the server log so you can grab links during local testing.
    #[default]
    Log,
    /// Emails are sent via SMTP. Requires smtp_* and from_* fields.
    Smtp,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct EmailConfig {
    #[serde(default)]
    pub mode: EmailMode,
    /// "From" address used on outbound mail. Required for any real send.
    pub from_address: Option<String>,
    /// Human-readable display name paired with from_address.
    pub from_name: Option<String>,
    /// SMTP-only fields — ignored when mode = log.
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    pub smtp_username: Option<String>,
    pub smtp_password: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct AdminSeedConfig {
    pub email: String,
    pub username: String,
    pub full_name: String,
    pub password: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TestUserConfig {
    pub email: String,
    pub username: String,
    pub full_name: String,
    pub password: String,
    pub membership_type: String,
    pub status: String,
    pub months_active: i64,
    pub bypass_dues: bool,
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MembershipTypeSeedConfig {
    pub name: String,
    pub slug: String,
    pub color: String,
    pub fee_cents: i64,
    pub billing_frequency: String, // "monthly" or "yearly"
}

impl Settings {
    pub fn new() -> Result<Self, ConfigError> {
        let config = Config::builder()
            // Add config files if they exist (in order of precedence, later overrides earlier)
            .add_source(File::with_name("/etc/coterie/config").required(false)) // System-wide
            .add_source(File::with_name("config/default").required(false)) // App default
            .add_source(File::with_name("config/local").required(false)) // Local overrides
            .add_source(File::with_name("config/seed").required(false)) // Seed data
            // Add environment variables (with COTERIE__ prefix, double underscore separates levels)
            .add_source(Environment::with_prefix("COTERIE").separator("__"))
            .build()?;

        config.try_deserialize()
    }

    /// Get the database URL, resolving relative paths against data_dir
    pub fn database_url(&self) -> String {
        let url = &self.database.url;
        // If it's a simple sqlite filename (not a full path), put it in data_dir
        // Handle both "sqlite://filename" and "sqlite:filename" forms
        let filename = url
            .strip_prefix("sqlite://")
            .or_else(|| url.strip_prefix("sqlite:"));
        if let Some(filename) = filename {
            if !filename.contains('/') {
                return format!("sqlite://{}/{}", self.server.data_dir, filename);
            }
        }
        url.clone()
    }
}

impl Default for SeedConfig {
    fn default() -> Self {
        Self {
            admin: AdminSeedConfig {
                email: "admin@coterie.local".to_string(),
                username: "admin".to_string(),
                full_name: "Admin User".to_string(),
                password: "admin123".to_string(),
            },
            test_users: vec![
                TestUserConfig {
                    email: "alice@example.com".to_string(),
                    username: "alice".to_string(),
                    full_name: "Alice Johnson".to_string(),
                    password: "password123".to_string(),
                    membership_type: "regular".to_string(),
                    status: "active".to_string(),
                    months_active: 18,
                    bypass_dues: false,
                    notes: None,
                },
                TestUserConfig {
                    email: "bob@example.com".to_string(),
                    username: "bob".to_string(),
                    full_name: "Bob Smith".to_string(),
                    password: "password123".to_string(),
                    membership_type: "student".to_string(),
                    status: "active".to_string(),
                    months_active: 12,
                    bypass_dues: false,
                    notes: None,
                },
                TestUserConfig {
                    email: "charlie@example.com".to_string(),
                    username: "charlie".to_string(),
                    full_name: "Charlie Brown".to_string(),
                    password: "password123".to_string(),
                    membership_type: "regular".to_string(),
                    status: "expired".to_string(),
                    months_active: 8,
                    bypass_dues: false,
                    notes: None,
                },
                TestUserConfig {
                    email: "dave@example.com".to_string(),
                    username: "dave".to_string(),
                    full_name: "Dave Wilson".to_string(),
                    password: "password123".to_string(),
                    membership_type: "regular".to_string(),
                    status: "pending".to_string(),
                    months_active: 0,
                    bypass_dues: false,
                    notes: None,
                },
            ],
            membership_types: vec![
                MembershipTypeSeedConfig {
                    name: "Regular".to_string(),
                    slug: "regular".to_string(),
                    color: "#2196F3".to_string(),
                    fee_cents: 5000, // $50
                    billing_frequency: "yearly".to_string(),
                },
                MembershipTypeSeedConfig {
                    name: "Student".to_string(),
                    slug: "student".to_string(),
                    color: "#4CAF50".to_string(),
                    fee_cents: 2500, // $25
                    billing_frequency: "yearly".to_string(),
                },
                MembershipTypeSeedConfig {
                    name: "Corporate".to_string(),
                    slug: "corporate".to_string(),
                    color: "#9C27B0".to_string(),
                    fee_cents: 50000, // $500
                    billing_frequency: "yearly".to_string(),
                },
                MembershipTypeSeedConfig {
                    name: "Lifetime".to_string(),
                    slug: "lifetime".to_string(),
                    color: "#FF9800".to_string(),
                    fee_cents: 50000, // $500 one-time
                    billing_frequency: "yearly".to_string(),
                },
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonblank_maps_empty_and_whitespace_to_none() {
        assert_eq!(nonblank(Some("".into())), None);
        assert_eq!(nonblank(Some("   ".into())), None);
        assert_eq!(nonblank(Some("\t\n".into())), None);
        assert_eq!(nonblank(None), None);
    }

    #[test]
    fn nonblank_preserves_real_values() {
        assert_eq!(
            nonblank(Some("whsec_abc123".into())),
            Some("whsec_abc123".into())
        );
    }
}
