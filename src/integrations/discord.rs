//! Discord integration. Reads its config from the DB on every event
//! (matching the email DynamicSender pattern) so admin edits take
//! effect without restart. Skips gracefully when:
//!
//!   - The integration is disabled
//!   - The member has no `discord_id` (we don't know who they are
//!     on Discord; nothing to sync)
//!   - Required role IDs aren't configured
//!
//! Failures are logged but never bubble up to the caller — a Discord
//! outage shouldn't fail an admin's "suspend member" action.

use async_trait::async_trait;
use std::sync::Arc;

use crate::{
    domain::{
        Announcement, Event, EventVisibility, Member, MemberStatus, NotificationChannel,
        NotificationTone,
    },
    error::Result,
    integrations::{
        discord_client::{DiscordClient, MessageTrust},
        Integration, IntegrationEvent,
    },
    repository::MemberRepository,
    service::{
        notification_service::policy,
        settings_service::{DbDiscordConfig, SettingsService},
    },
};

/// The first reason admin alerts cannot be posted with this config, or
/// `None` when everything needed is present.
fn admin_alerts_gap(cfg: &DbDiscordConfig) -> Option<&'static str> {
    if !cfg.enabled {
        Some("the Discord integration is disabled")
    } else if cfg.bot_token.is_empty() || cfg.guild_id.is_empty() {
        Some("the Discord bot token or guild ID is not set")
    } else if cfg.admin_alerts_channel_id.is_empty() {
        Some("no admin alerts channel is set")
    } else {
        None
    }
}

/// Summary returned by `reconcile_all`. Used to render an admin-facing
/// confirmation message and to log the daily sweep.
#[derive(Debug, Default, Clone)]
pub struct ReconcileSummary {
    /// Members evaluated (had a discord_id and a syncable status).
    pub processed: usize,
    /// Members skipped because their snowflake didn't validate.
    pub skipped_invalid_id: usize,
    /// Members skipped because their status isn't reconciled (Pending).
    pub skipped_pending: usize,
}

/// Whether `s` looks like a Discord snowflake (user / guild / role /
/// channel ID). Snowflakes are 17–20 ASCII digits as of 2026 and are
/// expected to keep growing slowly — accept up to 20 to give us a
/// year or two of headroom before this validator needs revisiting.
pub fn is_valid_snowflake(s: &str) -> bool {
    let len = s.len();
    (17..=20).contains(&len) && s.chars().all(|c| c.is_ascii_digit())
}

/// Build the announcement preview shown in the Discord post.
///
/// Prefers the first paragraph (text up to a blank line) when it's a
/// reasonable length; falls back to a char-boundary-safe ~280-char
/// truncate otherwise. The naive `&s[..280]` would panic on content
/// with a multi-byte UTF-8 character crossing the boundary (any emoji
/// or non-ASCII script will hit this).
fn build_announcement_preview(content: &str) -> String {
    const MAX_CHARS: usize = 280;
    const PARAGRAPH_BUDGET: usize = 500; // bytes — paragraphs longer than this fall through to char truncate

    let trimmed = content.trim();

    // Look for a paragraph break. Treat both \n\n and \r\n\r\n as a
    // separator — Coterie content can come from either Unix or Windows
    // editors via the admin form.
    let first_paragraph = trimmed
        .split_once("\n\n")
        .or_else(|| trimmed.split_once("\r\n\r\n"))
        .map(|(first, _)| first)
        .unwrap_or(trimmed);

    if first_paragraph.len() <= PARAGRAPH_BUDGET && !first_paragraph.is_empty() {
        // First paragraph is short enough to show in full. Add an
        // ellipsis only if there was more content after it.
        if first_paragraph.len() < trimmed.len() {
            format!("{}…", first_paragraph)
        } else {
            first_paragraph.to_string()
        }
    } else {
        // Char-boundary-safe truncation. Take MAX_CHARS chars regardless
        // of byte width.
        let mut out: String = trimmed.chars().take(MAX_CHARS).collect();
        if out.chars().count() < trimmed.chars().count() {
            out.push('…');
        }
        out
    }
}

/// The events-channel post for a newly created event. The title and
/// location are escaped: an event made by accepting a submission carries
/// the title its member typed.
fn format_event_post(event: &Event, base_url: &str) -> String {
    let prefix = match event.visibility {
        EventVisibility::AdminOnly => "**[Admin only]** ",
        EventVisibility::MembersOnly => "**[Members only]** ",
        EventVisibility::Public => "",
    };
    // `start_time` is the event's local wall-clock; label it with the
    // event's real zone abbreviation, not "UTC" (a remote member reading
    // a wrong zone would show up off by the org's offset).
    let when = format!(
        "{} {}",
        event.start_time.format("%a %b %d, %Y at %H:%M"),
        event.zone_abbr()
    );
    let location = event.location.as_deref().unwrap_or("(no location set)");
    let link = format!(
        "{}/portal/events/{}",
        base_url.trim_end_matches('/'),
        event.id
    );
    format!(
        "{}📅 **New event: {}**\n{}\nWhere: {}\nDetails: {}",
        prefix,
        escape_discord_markdown(&event.title),
        when,
        escape_discord_markdown(location),
        link,
    )
}

/// The announcements-channel post for a published announcement.
fn format_announcement_post(announcement: &Announcement, base_url: &str) -> String {
    let visibility_tag = if announcement.is_public {
        ""
    } else {
        "**[Members only]** "
    };
    // Trim the body for chat: full content can be long, the link drives
    // them to the portal for the rest.
    let preview = build_announcement_preview(&announcement.content);
    let link = format!("{}/portal/announcements", base_url.trim_end_matches('/'));
    format!(
        "{}📣 **{}**\n{}\n\n{}",
        visibility_tag,
        escape_discord_markdown(&announcement.title),
        preview,
        link,
    )
}

pub struct DiscordIntegration {
    settings: Arc<SettingsService>,
    /// Absolute Coterie base URL (from ServerConfig::base_url), used
    /// to build links in outgoing Discord messages so members can
    /// click through to events/announcements/payment pages.
    base_url: String,
    /// Overrides Discord's API root. `None` in production.
    api_base: Option<String>,
}

/// What became of an admin alert bound for the admin-alerts channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordDelivery {
    Sent,
    /// Nothing was attempted, and why — a configuration gap, not a
    /// failure.
    NotConfigured(&'static str),
    Failed(String),
}

/// Discord rejects message content over 2000 characters; stay under it
/// with room for the truncation mark.
const DISCORD_CONTENT_MAX_CHARS: usize = 1900;

/// Make plain text render literally on Discord.
///
/// Admin alerts are composed as plain text and routinely carry values a
/// member typed — a proposal title, a display name. Unescaped, that
/// text could bold or hide parts of the alert, start a code block that
/// swallows the rest, or dress a hostile URL as a masked link
/// (`[Review here](https://…)`). Every character Discord's markdown
/// gives meaning to is backslash-escaped, and `<` with it, which is
/// what `<@user>`, `<@&role>`, `<#channel>` and `<https://…>` all need
/// to start.
///
/// `@everyone` and `@here` are additionally broken with a zero-width
/// space so they do not even render as mentions. That is cosmetic: the
/// guarantee that nothing pings is `allowed_mentions` on the request
/// (see `discord_client::message_payload`), not this function.
pub fn escape_discord_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '[' | ']' | '<' | '>' | '#'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out.replace("@everyone", "@\u{200B}everyone")
        .replace("@here", "@\u{200B}here")
}

/// The Discord message for an admin alert: an icon by tone, the subject
/// in bold, the body beneath — both escaped, the whole thing bounded.
pub fn format_admin_alert(tone: NotificationTone, subject: &str, body: &str) -> String {
    let icon = match tone {
        NotificationTone::Alert => "⚠️",
        NotificationTone::Info => "🔔",
    };
    let content = format!(
        "{} **{}**\n{}",
        icon,
        escape_discord_markdown(subject),
        escape_discord_markdown(body)
    );
    if content.chars().count() > DISCORD_CONTENT_MAX_CHARS {
        let mut cut =
            crate::util::string::truncate_chars(&content, DISCORD_CONTENT_MAX_CHARS).to_string();
        cut.push('…');
        return cut;
    }
    content
}

impl DiscordIntegration {
    pub fn new(settings: Arc<SettingsService>, base_url: String) -> Self {
        Self {
            settings,
            base_url,
            api_base: None,
        }
    }

    /// Test seam: talk to a stub instead of discord.com.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_api_base(
        settings: Arc<SettingsService>,
        base_url: String,
        api_base: String,
    ) -> Self {
        Self {
            settings,
            base_url,
            api_base: Some(api_base),
        }
    }

    fn client(&self, bot_token: String) -> DiscordClient {
        match &self.api_base {
            Some(api_base) => DiscordClient::with_api_base(bot_token, api_base.clone()),
            None => DiscordClient::new(bot_token),
        }
    }

    /// Post an admin alert to the admin-alerts channel and say what
    /// happened. Does not consult the kind's toggle — `handle_event`
    /// does that first, and the settings page's test button bypasses it
    /// on purpose.
    pub async fn send_admin_alert(
        &self,
        tone: NotificationTone,
        subject: &str,
        body: &str,
    ) -> DiscordDelivery {
        let cfg = match self.settings.get_discord_config().await {
            Ok(cfg) => cfg,
            Err(e) => {
                return DiscordDelivery::Failed(format!("couldn't load Discord config: {}", e))
            }
        };
        if let Some(reason) = admin_alerts_gap(&cfg) {
            return DiscordDelivery::NotConfigured(reason);
        }
        let content = format_admin_alert(tone, subject, body);
        match self
            .client(cfg.bot_token)
            .send_message(
                &cfg.admin_alerts_channel_id,
                &content,
                MessageTrust::Untrusted,
            )
            .await
        {
            Ok(()) => DiscordDelivery::Sent,
            Err(e) => DiscordDelivery::Failed(e.to_string()),
        }
    }

    /// Why admin alerts cannot reach Discord right now, or `None` if
    /// they can. For the notification settings page.
    pub async fn admin_alerts_status(&self) -> Option<&'static str> {
        match self.settings.get_discord_config().await {
            Ok(cfg) => admin_alerts_gap(&cfg),
            Err(_) => Some("the stored bot token can't be decrypted"),
        }
    }

    /// Pull the live config + a ready-to-use HTTP client. Returns
    /// `None` if the integration is disabled or the bot token is
    /// empty/missing — in either case there's nothing to do.
    async fn load(&self) -> Option<(DbDiscordConfig, DiscordClient)> {
        let cfg = match self.settings.get_discord_config().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Discord integration: couldn't load config: {}", e);
                return None;
            }
        };
        if !cfg.enabled || cfg.bot_token.is_empty() || cfg.guild_id.is_empty() {
            return None;
        }
        let client = self.client(cfg.bot_token.clone());
        Some((cfg, client))
    }

    /// Apply roles for a member's CURRENT status. Logs and returns Ok
    /// for missing-role / missing-discord-id cases — skipping them is
    /// a feature, not a bug, and we don't want the admin's primary
    /// action to error because of an integration gap.
    async fn sync_roles(&self, member: &Member) {
        let Some((cfg, client)) = self.load().await else {
            return;
        };
        let Some(discord_id) = &member.discord_id else {
            tracing::debug!(
                "Discord sync skipped for member {}: no discord_id on file",
                member.id
            );
            return;
        };
        if !is_valid_snowflake(discord_id) {
            tracing::warn!(
                "Discord sync skipped for member {}: invalid discord_id {:?}",
                member.id,
                discord_id
            );
            return;
        }

        match member.status {
            MemberStatus::Active | MemberStatus::Honorary => {
                if !cfg.member_role_id.is_empty() {
                    if let Err(e) = client
                        .add_role(&cfg.guild_id, discord_id, &cfg.member_role_id)
                        .await
                    {
                        tracing::error!("Discord add member role for {}: {}", member.id, e);
                    }
                }
                if !cfg.expired_role_id.is_empty() {
                    if let Err(e) = client
                        .remove_role(&cfg.guild_id, discord_id, &cfg.expired_role_id)
                        .await
                    {
                        tracing::error!("Discord remove expired role for {}: {}", member.id, e);
                    }
                }
            }
            MemberStatus::Expired | MemberStatus::Suspended => {
                if !cfg.expired_role_id.is_empty() {
                    if let Err(e) = client
                        .add_role(&cfg.guild_id, discord_id, &cfg.expired_role_id)
                        .await
                    {
                        tracing::error!("Discord add expired role for {}: {}", member.id, e);
                    }
                }
                if !cfg.member_role_id.is_empty() {
                    if let Err(e) = client
                        .remove_role(&cfg.guild_id, discord_id, &cfg.member_role_id)
                        .await
                    {
                        tracing::error!("Discord remove member role for {}: {}", member.id, e);
                    }
                }
            }
            MemberStatus::Pending => {
                // Hasn't been approved yet — they shouldn't have ANY
                // Coterie-owned role. Strip both. They typically aren't
                // in the guild at all at this stage so the calls 404
                // quietly.
                if !cfg.member_role_id.is_empty() {
                    let _ = client
                        .remove_role(&cfg.guild_id, discord_id, &cfg.member_role_id)
                        .await;
                }
                if !cfg.expired_role_id.is_empty() {
                    let _ = client
                        .remove_role(&cfg.guild_id, discord_id, &cfg.expired_role_id)
                        .await;
                }
            }
        }
    }

    /// Post a message to a configured channel. No-op (with a debug
    /// trace) when the channel ID is empty — the operator just hasn't
    /// set up that channel.
    async fn post_to_channel(&self, channel_id: &str, content: &str) {
        let Some((_, client)) = self.load().await else {
            return;
        };
        if channel_id.is_empty() {
            return;
        }
        if let Err(e) = client
            .send_message(channel_id, content, MessageTrust::AdminAuthored)
            .await
        {
            tracing::error!("Discord send_message to channel {}: {}", channel_id, e);
        }
    }

    /// Walk every member with a discord_id and re-apply roles from
    /// scratch based on their current status. Idempotent — Discord's
    /// PUT-role endpoint is fine with re-adding a role they already
    /// have, and remove returns 404 (treated as success) if it's
    /// already gone.
    ///
    /// Caller is responsible for not running this concurrently with
    /// itself; a single 500-member club takes ~few seconds at the
    /// rate Discord allows. Failures per-member are logged and don't
    /// abort the rest of the sweep.
    pub async fn reconcile_all(&self, members: Arc<dyn MemberRepository>) -> ReconcileSummary {
        let mut summary = ReconcileSummary::default();
        if self.load().await.is_none() {
            return summary;
        }
        let all = match members.list_with_discord_id().await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("Discord reconcile: couldn't list members: {}", e);
                return summary;
            }
        };
        for m in &all {
            // Validate before counting as "processed" — we want the
            // summary to reflect actual sync attempts.
            let Some(id) = &m.discord_id else { continue };
            if !is_valid_snowflake(id) {
                summary.skipped_invalid_id += 1;
                continue;
            }
            if matches!(m.status, MemberStatus::Pending) {
                summary.skipped_pending += 1;
                continue;
            }
            self.sync_roles(m).await;
            summary.processed += 1;
        }
        summary
    }

    /// Strip any Coterie-managed role. Used on member deletion.
    async fn clear_roles(&self, member: &Member) {
        let Some((cfg, client)) = self.load().await else {
            return;
        };
        let Some(discord_id) = &member.discord_id else {
            return;
        };
        if !is_valid_snowflake(discord_id) {
            return;
        }
        if !cfg.member_role_id.is_empty() {
            let _ = client
                .remove_role(&cfg.guild_id, discord_id, &cfg.member_role_id)
                .await;
        }
        if !cfg.expired_role_id.is_empty() {
            let _ = client
                .remove_role(&cfg.guild_id, discord_id, &cfg.expired_role_id)
                .await;
        }
    }
}

#[async_trait]
impl Integration for DiscordIntegration {
    fn name(&self) -> &str {
        "Discord"
    }

    fn is_enabled(&self) -> bool {
        // Always "registered" — we re-check enable/configured state
        // on every event, since the DB is the source of truth and an
        // admin can flip it at any time.
        true
    }

    async fn health_check(&self) -> Result<()> {
        // Best-effort: if disabled or unconfigured, that's not an
        // error — it's "intentionally off." Only signal an error if
        // the integration is supposed to be working but can't reach
        // Discord.
        let Some((_, client)) = self.load().await else {
            return Ok(());
        };
        match client.get_current_user().await {
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn handle_event(&self, event: &IntegrationEvent) -> Result<()> {
        match event {
            IntegrationEvent::MemberActivated(m) => {
                self.sync_roles(m).await;
                Ok(())
            }
            IntegrationEvent::MemberExpired(m) => {
                self.sync_roles(m).await;
                Ok(())
            }
            IntegrationEvent::MemberUpdated { old, new } => {
                // Two reasons we'd need to act:
                //   1. Status changed → roles need to follow
                //   2. discord_id changed → strip old, apply new
                let status_changed = old.status != new.status;
                let id_changed = old.discord_id != new.discord_id;
                if id_changed {
                    // Make sure roles aren't lingering on the old user.
                    if old.discord_id.is_some() {
                        self.clear_roles(old).await;
                    }
                }
                if status_changed || id_changed {
                    self.sync_roles(new).await;
                }
                Ok(())
            }

            IntegrationEvent::EventPublished(event) => {
                let Some((cfg, _)) = self.load().await else {
                    return Ok(());
                };
                // AdminOnly events go to the admin alerts channel
                // (members shouldn't see those), public/members-only
                // go to the events channel.
                let channel = match event.visibility {
                    EventVisibility::AdminOnly => &cfg.admin_alerts_channel_id,
                    _ => &cfg.events_channel_id,
                };
                if channel.is_empty() {
                    return Ok(());
                }
                let content = format_event_post(event, &self.base_url);
                self.post_to_channel(channel, &content).await;
                Ok(())
            }

            IntegrationEvent::AnnouncementPublished(announcement) => {
                let Some((cfg, _)) = self.load().await else {
                    return Ok(());
                };
                if cfg.announcements_channel_id.is_empty() {
                    return Ok(());
                }
                let content = format_announcement_post(announcement, &self.base_url);
                self.post_to_channel(&cfg.announcements_channel_id, &content)
                    .await;
                Ok(())
            }

            // Content changes are deliberately silent on Discord.
            //
            // The useful Discord signal is "something new exists"; an
            // edit is not that, and posting one would be edit-spam
            // nobody asked for. A withdrawal is genuinely not actionable
            // here either — a Discord post cannot be recalled, and
            // announcing that something was retracted draws more
            // attention to it than the retraction removes.
            //
            // Handled explicitly rather than by a default arm so this
            // reads as a decision. A consumer that renders Coterie's
            // public content on its own surface makes the opposite
            // decision — see `integrations::public_site`.
            IntegrationEvent::EventUpdated(_)
            | IntegrationEvent::EventDeleted(_)
            | IntegrationEvent::AnnouncementUpdated(_)
            | IntegrationEvent::AnnouncementDeleted(_) => Ok(()),

            IntegrationEvent::AdminAlert {
                kind,
                subject,
                body,
            } => {
                if !policy::channel_enabled(&self.settings, *kind, NotificationChannel::Discord)
                    .await
                {
                    return Ok(());
                }
                if let DiscordDelivery::Failed(e) =
                    self.send_admin_alert(kind.info().tone, subject, body).await
                {
                    tracing::error!("Discord admin alert ({}): {}", kind.key(), e);
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod snowflake_tests {
    use super::*;

    #[test]
    fn accepts_valid() {
        assert!(is_valid_snowflake("123456789012345678")); // 18 digits
        assert!(is_valid_snowflake("12345678901234567")); // 17 digits
        assert!(is_valid_snowflake("12345678901234567890")); // 20 digits
    }

    #[test]
    fn rejects_invalid() {
        assert!(!is_valid_snowflake(""));
        assert!(!is_valid_snowflake("123")); // too short
        assert!(!is_valid_snowflake("123456789012345678901")); // too long (21)
        assert!(!is_valid_snowflake("user#1234")); // legacy username format
        assert!(!is_valid_snowflake("12345678901234567a")); // non-digit
        assert!(!is_valid_snowflake(" 123456789012345678")); // leading space
    }
}

#[cfg(test)]
mod preview_tests {
    use super::build_announcement_preview;

    #[test]
    fn short_single_paragraph_returned_verbatim() {
        let s = build_announcement_preview("We're meeting Saturday at 7pm.");
        assert_eq!(s, "We're meeting Saturday at 7pm.");
    }

    #[test]
    fn first_paragraph_with_more_content_gets_ellipsis() {
        let s = build_announcement_preview(
            "Quick note about Saturday.\n\nLong details follow about the event ...",
        );
        assert_eq!(s, "Quick note about Saturday.…");
    }

    #[test]
    fn long_first_paragraph_falls_back_to_char_truncate() {
        // Single paragraph longer than PARAGRAPH_BUDGET (500 bytes) → char-truncate to 280
        let long = "x".repeat(600);
        let s = build_announcement_preview(&long);
        assert_eq!(s.chars().filter(|c| *c == 'x').count(), 280);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn does_not_panic_on_multibyte_chars_at_boundary() {
        // 281 emojis = ~1124 bytes (each emoji is 4 bytes UTF-8). Naive
        // byte-slicing at index 280 would panic; char-aware truncation
        // works fine.
        let emoji_wall = "🎉".repeat(300);
        let s = build_announcement_preview(&emoji_wall);
        assert_eq!(s.chars().filter(|c| *c == '🎉').count(), 280);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn handles_crlf_paragraph_separator() {
        let s = build_announcement_preview("Hi.\r\n\r\nDetails ...");
        assert_eq!(s, "Hi.…");
    }

    #[test]
    fn empty_first_paragraph_falls_through() {
        // Leading blank lines shouldn't produce an empty preview.
        let s = build_announcement_preview("Real content");
        assert_eq!(s, "Real content");
    }
}

#[cfg(test)]
mod post_format_tests {
    use super::*;
    use crate::domain::AnnouncementType;
    use chrono::Utc;
    use uuid::Uuid;

    #[test]
    fn an_announcement_title_is_escaped_and_the_link_kept() {
        let announcement = Announcement {
            id: Uuid::new_v4(),
            title: "Party <@&42> [rsvp](https://evil.example)".to_string(),
            content: "Bring snacks.".to_string(),
            announcement_type: AnnouncementType::News,
            announcement_type_id: None,
            is_public: false,
            featured: false,
            image_url: None,
            published_at: Some(Utc::now()),
            scheduled_publish_at: None,
            scheduled_publish_timezone: "UTC".to_string(),
            created_by: Uuid::new_v4(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        assert_eq!(
            format_announcement_post(&announcement, "https://club.example/"),
            "**[Members only]** 📣 **Party \\<@&42\\> \\[rsvp\\](https://evil.example)**\n\
             Bring snacks.\n\nhttps://club.example/portal/announcements"
        );
    }
}

#[cfg(test)]
mod admin_alert_format_tests {
    use super::*;
    use crate::integrations::discord_client::message_payload;

    /// The characters of `text` that Discord would still treat as
    /// markup: every special character not preceded by its own
    /// backslash.
    fn live_markup(text: &str) -> String {
        let mut live = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                chars.next();
            } else if "*_~`|[]<>#".contains(c) {
                live.push(c);
            }
        }
        live
    }

    #[test]
    fn member_text_cannot_mention_anyone() {
        let out = escape_discord_markdown("@everyone @here <@123456789012345678> <@&42> <#7>");
        assert!(!out.contains("@everyone"));
        assert!(!out.contains("@here"));
        assert_eq!(live_markup(&out), "", "unescaped markup left in {out:?}");
        assert!(out.contains("\\<@123456789012345678\\>"));
    }

    #[test]
    fn member_text_cannot_format_or_mask_links() {
        let out = escape_discord_markdown(
            "**bold** _i_ ~~s~~ `code` ```block``` ||spoiler|| [Review](https://evil.example) \
             <https://evil.example>\n# heading\n> quote",
        );
        assert_eq!(live_markup(&out), "", "unescaped markup left in {out:?}");
        assert!(out.contains("\\[Review\\](https://evil.example)"));
        assert_eq!(escape_discord_markdown("a\\*b"), "a\\\\\\*b");
    }

    #[test]
    fn our_own_links_survive_escaping() {
        let url =
            "https://club.example/portal/admin/submissions/123e4567-e89b-12d3-a456-426614174000";
        assert_eq!(escape_discord_markdown(url), url);
    }

    #[test]
    fn alert_is_bounded_and_keeps_its_own_bold_subject() {
        let short = format_admin_alert(NotificationTone::Info, "New *proposal*", "body");
        assert_eq!(short, "🔔 **New \\*proposal\\***\nbody");
        let long = format_admin_alert(NotificationTone::Alert, "s", &"x".repeat(5000));
        assert!(long.starts_with("⚠️ **s**\n"));
        assert_eq!(long.chars().count(), DISCORD_CONTENT_MAX_CHARS + 1);
    }

    #[test]
    fn untrusted_payload_disables_mention_parsing_and_embeds() {
        let payload = message_payload("@everyone", MessageTrust::Untrusted);
        assert_eq!(payload["allowed_mentions"]["parse"], serde_json::json!([]));
        assert_eq!(payload["flags"], 4);
    }

    #[test]
    fn no_message_of_either_kind_can_mention_anyone() {
        for trust in [MessageTrust::AdminAuthored, MessageTrust::Untrusted] {
            let payload = message_payload("@everyone <@&42>", trust);
            assert_eq!(
                payload["allowed_mentions"],
                serde_json::json!({ "parse": [] }),
                "{trust:?}"
            );
        }
        let post = message_payload("hello", MessageTrust::AdminAuthored);
        assert!(post.get("flags").is_none(), "event links still unfurl");
    }
}
