pub mod admin;
mod announcements;
pub mod dashboard;
mod donations;
mod events;
pub mod form_page;
mod partials;
// Public so the annual-dues-statement total (`receipts::annual_dues_cents`)
// can be unit-tested from the offline Stripe-import integration test.
pub mod payments;
pub mod profile;
mod restore;
pub mod security;
pub mod submissions;

use crate::api::{middleware::security::MULTIPART_BODY_LIMIT, state::AppState};
use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{delete, get, post, put},
    Router,
};

pub fn create_portal_routes(state: AppState) -> Router<AppState> {
    // Member-proposal-submissions routes. Both the member-facing and the
    // admin-facing groups are gated by `require_submissions_enabled` so
    // that when the org toggle is off (default) the routes 404 — no
    // submission surface exists. The auth gate (member vs admin) is
    // layered by the router each group is merged into.
    let admin_submission_routes = Router::new()
        .route(
            "/submissions",
            get(admin::submissions::admin_submissions_page),
        )
        .route(
            "/submissions/:id",
            get(admin::submissions::admin_submission_detail_page),
        )
        .route(
            "/submissions/:id/review",
            post(admin::submissions::admin_start_review),
        )
        .route(
            "/submissions/:id/accept",
            post(admin::submissions::admin_accept_submission),
        )
        .route(
            "/submissions/:id/decline",
            post(admin::submissions::admin_decline_submission),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::middleware::auth::require_submissions_enabled,
        ));

    // The two submission forms carry a PDF of up to 10MB, so they opt out
    // of axum's 2MB extractor default the same way the admin image forms
    // do below — otherwise a form with an ordinary attachment could not
    // be read at all.
    //
    // Every route given this limit must also be listed in
    // `middleware::security::UPLOAD_PATHS`: the CSRF layer runs above the
    // router and holds any other multipart body to 1MB.
    let attachment_limit = DefaultBodyLimit::max(MULTIPART_BODY_LIMIT);
    let member_submission_routes = Router::new()
        .route("/submissions", get(submissions::submissions_page))
        .route(
            "/submissions",
            post(submissions::create_submission).layer(attachment_limit),
        )
        .route("/submissions/new", get(submissions::new_submission_page))
        .route("/submissions/:id", get(submissions::submission_detail_page))
        .route(
            "/submissions/:id/update",
            post(submissions::update_submission).layer(attachment_limit),
        )
        .route(
            "/submissions/:id/withdraw",
            post(submissions::withdraw_submission),
        )
        .route(
            "/submissions/:id/delete",
            post(submissions::delete_submission),
        )
        .route(
            "/submissions/:id/reopen",
            post(submissions::reopen_submission),
        )
        .route(
            "/submissions/:id/attachment",
            get(submissions::download_attachment),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::middleware::auth::require_submissions_enabled,
        ));

    // Admin routes — gated at the middleware layer by require_admin_redirect.
    // Non-admins hitting these routes are redirected to /portal/dashboard.
    // Note: there's no bare /portal/admin landing page. The admin nav
    // dropdown links directly to /portal/admin/members, /events, etc.
    // If a member ever hits /portal/admin directly, axum returns 404
    // and the user can use the navigation.
    //
    // The event/announcement forms that carry an image (create, update,
    // and the incomplete-draft form) opt out of axum's 2MB extractor
    // default, up to what the CSRF layer has already agreed to buffer for
    // the same request. Nothing else is widened.
    let image_upload_limit = DefaultBodyLimit::max(MULTIPART_BODY_LIMIT);
    let admin_routes = Router::new()
        .route("/members", get(admin::members::list::admin_members_page))
        .route("/members/export", get(admin::members::admin_members_export))
        .route(
            "/members/import",
            get(admin::members::admin_members_import_page),
        )
        .route(
            "/members/import",
            post(admin::members::admin_members_import),
        )
        .route(
            "/members/new",
            get(admin::members::create::admin_new_member_page),
        )
        .route(
            "/members/new",
            post(admin::members::create::admin_create_member),
        )
        .route(
            "/members/:id",
            get(admin::members::detail::admin_member_detail_page)
                .delete(admin::members::quick_actions::admin_delete_member),
        )
        .route(
            "/members/:id/reset-password",
            post(admin::members::quick_actions::admin_send_password_reset),
        )
        .route(
            "/members/:id/custom-fields",
            post(admin::member_fields::admin_save_member_custom_fields),
        )
        .route(
            "/settings/member-fields",
            get(admin::member_fields::admin_member_fields_page)
                .post(admin::member_fields::admin_create_member_field),
        )
        .route(
            "/settings/member-fields/:id/update",
            post(admin::member_fields::admin_update_member_field),
        )
        .route(
            "/settings/member-fields/:id/delete",
            post(admin::member_fields::admin_delete_member_field),
        )
        .route(
            "/members/:id/update",
            post(admin::members::detail::admin_update_member),
        )
        .route(
            "/members/:id/activate",
            post(admin::members::status::admin_activate_member),
        )
        .route(
            "/members/:id/suspend",
            post(admin::members::status::admin_suspend_member),
        )
        .route(
            "/members/:id/extend-dues",
            post(admin::members::dues::admin_extend_dues),
        )
        .route(
            "/members/:id/set-dues",
            post(admin::members::dues::admin_set_dues),
        )
        .route(
            "/members/:id/expire-now",
            post(admin::members::status::admin_expire_now),
        )
        .route(
            "/members/:id/payments",
            get(admin::members::dues::admin_member_payments),
        )
        // Per-member receipt + annual statement, for support. Same
        // printable artifacts the member sees, reachable by an admin for
        // any member.
        .route(
            "/members/:id/receipt/:payment_id",
            get(payments::receipts::admin_member_receipt_page),
        )
        .route(
            "/members/:id/statement/:year",
            get(payments::receipts::admin_member_statement_page),
        )
        .route(
            "/members/:id/record-payment",
            get(admin::members::payments::admin_record_payment_page),
        )
        .route(
            "/members/:id/record-payment",
            post(admin::members::payments::admin_record_payment_submit),
        )
        .route(
            "/payments/:id/refund",
            post(admin::payments::admin_refund_payment),
        )
        .route(
            "/members/:id/resend-verification",
            post(admin::members::verification::admin_resend_verification),
        )
        .route(
            "/members/:id/discord-id",
            post(admin::members::discord::admin_update_discord_id),
        )
        // Events
        .route("/events", get(admin::events::admin_events_page))
        .route("/events/new", get(admin::events::admin_new_event_page))
        .route(
            "/events/new",
            post(admin::events::admin_create_event).layer(image_upload_limit),
        )
        // Incomplete drafts of the "new event" form. A draft is posted
        // back as the same multipart form, image included.
        .route(
            "/events/drafts/:id",
            get(admin::events::admin_event_draft_page)
                .post(admin::events::admin_submit_event_draft)
                .layer(image_upload_limit),
        )
        .route(
            "/events/drafts/:id/delete",
            post(admin::drafts::admin_delete_event_draft),
        )
        .route("/events/:id", get(admin::events::admin_event_detail_page))
        .route(
            "/events/:id/update",
            post(admin::events::admin_update_event).layer(image_upload_limit),
        )
        .route(
            "/events/:id/delete",
            post(admin::events::admin_delete_event),
        )
        // Per-item resend to the companion public site: the retry when a
        // notification failed, and the recovery path when the automatic
        // one is broken. Per item, not a global rebuild — an admin using
        // it wants an answer about the one item in front of them.
        .route(
            "/events/:id/resend-public-site",
            post(admin::events::admin_resend_event_to_public_site),
        )
        // Paid-event roster actions. Admin-authed + CSRF-protected by
        // the layers on this router; each handler audits its own action.
        .route(
            "/events/:id/roster/at-the-door",
            post(admin::events::admin_roster_record_at_the_door),
        )
        .route(
            "/events/:id/roster/comp",
            post(admin::events::admin_roster_comp_seat),
        )
        .route(
            "/events/:id/roster/release",
            post(admin::events::admin_roster_release_seat),
        )
        // Per-occurrence exception handlers (cancel / override /
        // restore one occurrence within a recurring series).
        .route(
            "/events/series/:id",
            get(admin::events::admin_event_series_detail_page),
        )
        // Paid-class controls: what the pass costs, and the enrollment
        // roster's operator actions. Admin-authed + CSRF-protected by the
        // layers on this router; each handler audits its own action.
        // Refunding an enrollment goes through /payments/:id/refund,
        // which cancels the enrollment and its future sessions.
        .route(
            "/events/series/:id/pricing",
            post(admin::events::admin_update_series_pricing),
        )
        .route(
            "/events/series/:id/enrollments/at-the-door",
            post(admin::events::admin_enrollment_record_at_the_door),
        )
        .route(
            "/events/series/:id/enrollments/comp",
            post(admin::events::admin_enrollment_comp),
        )
        .route(
            "/events/series/:id/enrollments/release",
            post(admin::events::admin_enrollment_release),
        )
        .route(
            "/events/series/:id/occurrences/:index/override",
            get(admin::events::admin_occurrence_override_form),
        )
        .route(
            "/events/series/:id/occurrences/:index/cancel",
            post(admin::events::admin_cancel_event_occurrence),
        )
        .route(
            "/events/series/:id/occurrences/:index/override",
            post(admin::events::admin_override_event_occurrence),
        )
        .route(
            "/events/series/:id/occurrences/:index/restore",
            post(admin::events::admin_restore_event_occurrence),
        )
        // Announcements
        .route(
            "/announcements",
            get(admin::announcements::admin_announcements_page),
        )
        .route(
            "/announcements/new",
            get(admin::announcements::admin_new_announcement_page),
        )
        .route(
            "/announcements/new",
            post(admin::announcements::admin_create_announcement).layer(image_upload_limit),
        )
        .route(
            "/announcements/drafts/:id",
            get(admin::announcements::admin_announcement_draft_page)
                .post(admin::announcements::admin_submit_announcement_draft)
                .layer(image_upload_limit),
        )
        .route(
            "/announcements/drafts/:id/delete",
            post(admin::drafts::admin_delete_announcement_draft),
        )
        // The dashboard's "you have incomplete drafts" notice, for
        // admins only — hence here and not beside the dashboard route.
        .route("/drafts/notice", get(admin::drafts::admin_drafts_notice))
        .route(
            "/announcements/:id",
            get(admin::announcements::admin_announcement_detail_page),
        )
        .route(
            "/announcements/:id/update",
            post(admin::announcements::admin_update_announcement).layer(image_upload_limit),
        )
        .route(
            "/announcements/:id/delete",
            post(admin::announcements::admin_delete_announcement),
        )
        .route(
            "/announcements/:id/publish",
            post(admin::announcements::admin_publish_announcement),
        )
        .route(
            "/announcements/:id/unpublish",
            post(admin::announcements::admin_unpublish_announcement),
        )
        .route(
            "/announcements/:id/resend-public-site",
            post(admin::announcements::admin_resend_announcement_to_public_site),
        )
        // Type management. Membership-type routes are registered first
        // with static `membership` segments so Axum's static-over-dynamic
        // matching prefers them; event/announcement types share a single
        // handler set parameterized by `:kind` ("event" | "announcement").
        .route("/types", get(admin::types::admin_types_page))
        .route(
            "/types/membership/new",
            get(admin::types::admin_new_membership_type_page),
        )
        .route(
            "/types/membership/new",
            post(admin::types::admin_create_membership_type),
        )
        .route(
            "/types/membership/:id",
            get(admin::types::admin_edit_membership_type_page),
        )
        .route(
            "/types/membership/:id",
            post(admin::types::admin_update_membership_type),
        )
        .route(
            "/types/membership/:id/delete",
            post(admin::types::admin_delete_membership_type),
        )
        .route(
            "/types/:kind/new",
            get(admin::types::admin_new_basic_type_page),
        )
        .route(
            "/types/:kind/new",
            post(admin::types::admin_create_basic_type),
        )
        .route(
            "/types/:kind/:id",
            get(admin::types::admin_edit_basic_type_page),
        )
        .route(
            "/types/:kind/:id",
            post(admin::types::admin_update_basic_type),
        )
        .route(
            "/types/:kind/:id/delete",
            post(admin::types::admin_delete_basic_type),
        )
        // Settings
        .route("/settings", get(admin::settings::admin_settings_page))
        .route("/settings", post(admin::settings::admin_update_setting))
        // Email settings (dedicated page with test button)
        .route("/settings/email", get(admin::email::email_settings_page))
        .route("/settings/email", post(admin::email::update_email_settings))
        .route("/settings/email/test", post(admin::email::send_test_email))
        // Discord settings (dedicated page with test connection button)
        .route(
            "/settings/discord",
            get(admin::discord::discord_settings_page),
        )
        .route(
            "/settings/discord",
            post(admin::discord::update_discord_settings),
        )
        .route(
            "/settings/discord/test",
            post(admin::discord::test_discord_connection),
        )
        .route(
            "/settings/discord/reconcile",
            post(admin::discord::reconcile_roles),
        )
        // Notification settings: recipients, per-kind channel toggles,
        // member-email switches, and a send-test button.
        .route(
            "/settings/notifications",
            get(admin::notifications::notification_settings_page)
                .post(admin::notifications::update_notification_settings),
        )
        .route(
            "/settings/notifications/test",
            post(admin::notifications::send_test_notification),
        )
        // Stripe settings (dedicated page with test-connection button).
        // Stripe config is DB-backed + hot-reloaded on save.
        .route("/settings/stripe", get(admin::stripe::stripe_settings_page))
        .route(
            "/settings/stripe",
            post(admin::stripe::update_stripe_settings),
        )
        .route(
            "/settings/stripe/test",
            post(admin::stripe::test_stripe_connection),
        )
        // UniFi settings (dedicated page with test-connection button).
        // UniFi config is DB-backed + read at operation time.
        .route("/settings/unifi", get(admin::unifi::unifi_settings_page))
        .route("/settings/unifi", post(admin::unifi::update_unifi_settings))
        .route(
            "/settings/unifi/test",
            post(admin::unifi::test_unifi_connection),
        )
        // Billing settings (Stripe-sub → Coterie-managed bulk migration)
        .route(
            "/settings/billing",
            get(admin::billing::billing_settings_page),
        )
        .route(
            "/settings/billing/migrate-stripe-subs",
            post(admin::billing::bulk_migrate_stripe_subs),
        )
        .route(
            "/settings/billing/import-stripe-history",
            post(admin::billing::import_stripe_history),
        )
        // Read-only billing dashboard: upcoming charges, recent
        // failures, revenue by month. Actions stay on the per-member
        // page.
        .route(
            "/billing/dashboard",
            get(admin::billing::billing_dashboard_page),
        )
        // Finance — expense ledger CRUD + reconciliation reports.
        //
        // NOTE: the `money_limiter` rate limiter is intentionally NOT
        // applied here. That limiter exists for endpoints that
        // initiate Stripe charges; recording an internal expense or
        // viewing a report doesn't move money in the
        // payment-processor sense. The shared admin gate +
        // require_admin_redirect + CSRF middleware tree already
        // covers these routes.
        .route(
            "/finance/expenses",
            get(admin::finance::expenses::list_page),
        )
        .route(
            "/finance/expenses/new",
            get(admin::finance::expenses::new_page),
        )
        .route("/finance/expenses", post(admin::finance::expenses::create))
        .route(
            "/finance/expenses/:id/edit",
            get(admin::finance::expenses::edit_page),
        )
        .route(
            "/finance/expenses/:id",
            post(admin::finance::expenses::update),
        )
        .route(
            "/finance/expenses/:id/delete",
            post(admin::finance::expenses::delete),
        )
        .route(
            "/finance/categories",
            get(admin::finance::categories::list_page),
        )
        .route(
            "/finance/categories/new",
            get(admin::finance::categories::new_page),
        )
        .route(
            "/finance/categories",
            post(admin::finance::categories::create),
        )
        .route(
            "/finance/categories/:id/edit",
            get(admin::finance::categories::edit_page),
        )
        .route(
            "/finance/categories/:id",
            post(admin::finance::categories::update),
        )
        .route(
            "/finance/categories/:id/delete",
            post(admin::finance::categories::delete),
        )
        .route(
            "/finance/categories/:id/activate",
            post(admin::finance::categories::activate),
        )
        .route(
            "/finance/categories/:id/deactivate",
            post(admin::finance::categories::deactivate),
        )
        .route(
            "/finance/accounts",
            get(admin::finance::accounts::list_page),
        )
        .route(
            "/finance/accounts/new",
            get(admin::finance::accounts::new_page),
        )
        .route("/finance/accounts", post(admin::finance::accounts::create))
        .route(
            "/finance/accounts/:id/edit",
            get(admin::finance::accounts::edit_page),
        )
        .route(
            "/finance/accounts/:id",
            post(admin::finance::accounts::update),
        )
        .route(
            "/finance/accounts/:id/delete",
            post(admin::finance::accounts::delete),
        )
        .route(
            "/finance/accounts/:id/activate",
            post(admin::finance::accounts::activate),
        )
        .route(
            "/finance/accounts/:id/deactivate",
            post(admin::finance::accounts::deactivate),
        )
        .route(
            "/finance/reports/monthly",
            get(admin::finance::reports::monthly_report),
        )
        .route(
            "/finance/reports/annual",
            get(admin::finance::reports::annual_report),
        )
        .route(
            "/finance/reports/tax-prep",
            get(admin::finance::reports::tax_prep_csv),
        )
        // Audit log viewer + CSV export
        .route("/audit", get(admin::audit::audit_log_page))
        .route("/audit/export", get(admin::audit::audit_log_export))
        // Member proposal submissions review queue. Merged in with its
        // own submissions-enabled gate; the admin gate below covers it too.
        .merge(admin_submission_routes)
        // CSRF is enforced at the top of the application router (see
        // `middleware::security::csrf_protect_unless_exempt`); only the
        // admin gate is layered here.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::middleware::auth::require_admin_redirect,
        ));

    // Restoration routes — allow Expired members alongside Active/Honorary.
    // These are the narrow set of routes an Expired member needs to pay
    // their dues and reactivate their account. Nothing else.
    let restorable_routes = Router::new()
        .route("/restore", get(restore::restore_page))
        // Dues-warning banner (loaded on every portal page by base.html)
        .route("/api/dues-warning", get(dashboard::dues_warning))
        // Payment pages
        .route("/payments/new", get(payments::flow::payment_new_page))
        .route(
            "/payments/methods",
            get(payments::saved_cards::payment_methods_page),
        )
        .route(
            "/payments/success",
            get(payments::flow::payment_success_page),
        )
        .route("/payments/cancel", get(payments::flow::payment_cancel_page))
        // Receipts. Restorable scope: Expired members can still pull
        // historical receipts (for tax filing) even though they aren't
        // currently Active.
        .route("/payments/receipts", get(payments::receipts::receipts_page))
        .route(
            "/payments/:payment_id/receipt",
            get(payments::receipts::receipt_page),
        )
        // Annual dues statement for a given calendar year (printable,
        // for a tax write-off). Restorable scope: Expired members keep
        // access for prior-year tax filing.
        .route(
            "/payments/statement/:year",
            get(payments::receipts::statement_page),
        )
        // Payment/card APIs
        .route(
            "/api/payments/checkout",
            post(payments::checkout::checkout_api),
        )
        .route(
            "/api/payments/charge-saved",
            post(payments::checkout::charge_saved_card_api),
        )
        .route(
            "/api/payments/list",
            get(payments::views::payments_list_api),
        )
        .route(
            "/api/payments/summary",
            get(payments::views::payments_summary_api),
        )
        .route(
            "/api/payments/dues-status",
            get(payments::views::dues_status_api),
        )
        .route("/api/payments/next-due", get(payments::views::next_due_api))
        .route(
            "/api/payments/cards",
            get(payments::saved_cards::saved_cards_html_api),
        )
        .route(
            "/api/payments/cards/:card_id",
            delete(payments::saved_cards::delete_card_api),
        )
        .route(
            "/api/payments/cards/:card_id/default",
            put(payments::saved_cards::set_default_card_api),
        )
        .route(
            "/api/payments/auto-renew",
            post(payments::saved_cards::update_auto_renew_api),
        )
        // CSRF is enforced at the application root; only the auth gate
        // is layered per-router.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::middleware::auth::require_restorable,
        ));

    // Active-only routes — standard member pages. Expired members hitting
    // these get bounced to /portal/restore by require_auth_redirect.
    let active_only_routes = Router::new()
        .route("/dashboard", get(dashboard::member_dashboard))
        .route("/events", get(events::events_page))
        .route("/announcements", get(announcements::announcements_page))
        .route("/payments", get(payments::views::payments_page))
        .route("/donate", get(donations::donate_page))
        .route("/profile", get(profile::profile_page))
        .route("/profile", post(profile::update_profile))
        .route(
            "/profile/custom-fields",
            post(profile::update_custom_fields),
        )
        .route("/profile/password", post(profile::update_password))
        .route("/profile/email", post(profile::request_email_change))
        .route(
            "/profile/email/confirm",
            post(profile::confirm_email_change),
        )
        .route("/profile/security", get(security::security_page))
        .route(
            "/profile/security/totp/enroll/start",
            post(security::enroll_start),
        )
        .route(
            "/profile/security/totp/enroll/confirm",
            post(security::enroll_confirm),
        )
        .route("/profile/security/totp/disable", post(security::disable))
        .route(
            "/profile/security/totp/recovery-codes/regenerate",
            post(security::regenerate_recovery_codes),
        )
        // API endpoints (HTMX fragments) — for Active members only
        .route("/api/events/upcoming", get(dashboard::upcoming_events))
        .route("/api/events/list", get(events::events_list_api))
        .route("/api/events/:id/rsvp", post(events::rsvp_event))
        .route("/api/events/:id/cancel", post(events::cancel_rsvp_event))
        // Class pass: bought once at series scope, not per occurrence.
        .route("/api/series/:id/enroll", post(events::enroll_in_series))
        .route(
            "/api/announcements/list",
            get(announcements::announcements_list_api),
        )
        .route("/api/payments/recent", get(dashboard::recent_payments))
        .route("/api/donate", post(donations::donate_api))
        // Member proposal submissions (own list/create/edit/withdraw +
        // gated attachment download). Merged in with its own
        // submissions-enabled gate; the active-member gate below covers it.
        .merge(member_submission_routes)
        // CSRF is enforced at the application root; only the auth gate
        // is layered per-router.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            crate::api::middleware::auth::require_auth_redirect,
        ));

    Router::new()
        .nest("/admin", admin_routes)
        .merge(restorable_routes)
        .merge(active_only_routes)
}

// Shared types used across portal modules
pub struct MemberInfo {
    pub id: uuid::Uuid,
    pub username: String,
    pub full_name: String,
    pub email: String,
    pub status: crate::domain::MemberStatus,
    pub membership_type: String,
    pub joined_at: chrono::DateTime<chrono::Utc>,
    pub dues_paid_until: Option<chrono::DateTime<chrono::Utc>>,
}

pub fn is_admin(member: &crate::domain::Member) -> bool {
    member.is_admin
}
