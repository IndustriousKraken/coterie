-- Notification settings: who receives admin notifications, and a
-- per-kind, per-channel on/off switch for every notification Coterie
-- sends. The set of kinds is the registry in src/domain/notification.rs;
-- tests/notification_registry_test.rs fails if the two drift.
--
-- Defaults preserve what an existing deployment already receives: every
-- alert that existed before this migration is on for both email and
-- Discord. The one deliberate change is the email recipient, which was
-- the single `org.contact_email` address and is now every admin
-- (`all_admins`). `contact_email` and `custom` restore the alternatives.
--
-- These rows live in their own `notifications` category, which the
-- generic settings page does not list — they are edited on the dedicated
-- page at /portal/admin/settings/notifications, which validates them.
INSERT INTO app_settings (key, value, value_type, category, description, is_sensitive) VALUES
    ('notifications.admin_email_mode', 'all_admins', 'string', 'notifications',
     'Who receives admin notification emails: all_admins, contact_email, or custom.', 0),
    ('notifications.admin_email_custom', '', 'string', 'notifications',
     'Comma-separated addresses used when the admin email mode is custom.', 0),

    ('notifications.submission_created.email', 'true', 'boolean', 'notifications', 'New submission received (email)', 0),
    ('notifications.submission_created.discord', 'true', 'boolean', 'notifications', 'New submission received (Discord)', 0),
    ('notifications.submission_reopened_or_withdrawn.email', 'true', 'boolean', 'notifications', 'Submission re-opened or withdrawn (email)', 0),
    ('notifications.submission_reopened_or_withdrawn.discord', 'false', 'boolean', 'notifications', 'Submission re-opened or withdrawn (Discord)', 0),

    ('notifications.signup_awaiting_approval.email', 'true', 'boolean', 'notifications', 'New signup awaiting approval (email)', 0),
    ('notifications.signup_awaiting_approval.discord', 'true', 'boolean', 'notifications', 'New signup awaiting approval (Discord)', 0),
    ('notifications.admin_role_changed.email', 'true', 'boolean', 'notifications', 'Admin role granted or revoked (email)', 0),
    ('notifications.admin_role_changed.discord', 'true', 'boolean', 'notifications', 'Admin role granted or revoked (Discord)', 0),

    ('notifications.donation_received.email', 'true', 'boolean', 'notifications', 'Donation received (email)', 0),
    ('notifications.donation_received.discord', 'false', 'boolean', 'notifications', 'Donation received (Discord)', 0),
    ('notifications.payment_failed.email', 'true', 'boolean', 'notifications', 'Payment failed or renewal gave up (email)', 0),
    ('notifications.payment_failed.discord', 'true', 'boolean', 'notifications', 'Payment failed or renewal gave up (Discord)', 0),
    ('notifications.refund_issued.email', 'true', 'boolean', 'notifications', 'Refund issued (email)', 0),
    ('notifications.refund_issued.discord', 'true', 'boolean', 'notifications', 'Refund issued (Discord)', 0),
    ('notifications.partial_refund.email', 'true', 'boolean', 'notifications', 'Partial refund made in Stripe (email)', 0),
    ('notifications.partial_refund.discord', 'true', 'boolean', 'notifications', 'Partial refund made in Stripe (Discord)', 0),
    ('notifications.subscription_cancelled.email', 'true', 'boolean', 'notifications', 'Member cancelled their Stripe subscription (email)', 0),
    ('notifications.subscription_cancelled.discord', 'true', 'boolean', 'notifications', 'Member cancelled their Stripe subscription (Discord)', 0),
    ('notifications.auto_renew_card_removed.email', 'true', 'boolean', 'notifications', 'Auto-renew member removed their last card (email)', 0),
    ('notifications.auto_renew_card_removed.discord', 'true', 'boolean', 'notifications', 'Auto-renew member removed their last card (Discord)', 0),

    ('notifications.stripe_webhook_rejected.email', 'true', 'boolean', 'notifications', 'Stripe webhook rejected (email)', 0),
    ('notifications.stripe_webhook_rejected.discord', 'true', 'boolean', 'notifications', 'Stripe webhook rejected (Discord)', 0),
    ('notifications.paid_dues_not_extended.email', 'true', 'boolean', 'notifications', 'Paid but dues not extended (email)', 0),
    ('notifications.paid_dues_not_extended.discord', 'true', 'boolean', 'notifications', 'Paid but dues not extended (Discord)', 0),
    ('notifications.non_usd_invoice.email', 'true', 'boolean', 'notifications', 'Non-USD Stripe invoice refused (email)', 0),
    ('notifications.non_usd_invoice.discord', 'true', 'boolean', 'notifications', 'Non-USD Stripe invoice refused (Discord)', 0),
    ('notifications.renewal_schedule_failed.email', 'true', 'boolean', 'notifications', 'Renewal charged but next renewal not scheduled (email)', 0),
    ('notifications.renewal_schedule_failed.discord', 'true', 'boolean', 'notifications', 'Renewal charged but next renewal not scheduled (Discord)', 0),

    ('notifications.submission_decision.email', 'true', 'boolean', 'notifications', 'Submission decision, to the submitting member (email)', 0),
    ('notifications.welcome_email.email', 'true', 'boolean', 'notifications', 'Welcome email (email)', 0),
    ('notifications.dues_reminder.email', 'true', 'boolean', 'notifications', 'Dues reminder and upcoming auto-renewal notice (email)', 0),
    ('notifications.event_reminder.email', 'true', 'boolean', 'notifications', 'Event reminder (email)', 0),

    -- "Send test notification" status display
    ('notifications.last_test_at', '', 'string', 'notifications',
     'When the last test notification was sent (ISO 8601, empty if never)', 0),
    ('notifications.last_test_ok', 'false', 'boolean', 'notifications',
     'Whether the last test notification was delivered', 0),
    ('notifications.last_test_error', '', 'string', 'notifications',
     'What went wrong in the last test (empty on success)', 0);
