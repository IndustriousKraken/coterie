//! Admin notifications about members: a signup that needs approval, and
//! a change to who holds the admin role.
//!
//! Both are queued on the integration manager's background worker, so
//! neither the person verifying their email nor the admin saving a
//! member form waits on delivery, and a delivery failure cannot fail
//! what they did.

use uuid::Uuid;

use crate::{
    domain::{Member, MemberStatus, NotificationKind},
    integrations::IntegrationEvent,
    util::string::single_line,
};

use super::MemberService;

const NAME_SHOWN_CHARS: usize = 80;

fn describe(member: &Member) -> String {
    format!(
        "{} ({})",
        single_line(&member.full_name, NAME_SHOWN_CHARS),
        single_line(&member.email, 254)
    )
}

impl MemberService {
    fn member_admin_url(&self, member_id: Uuid) -> String {
        format!(
            "{}/portal/admin/members/{}",
            self.base_url.trim_end_matches('/'),
            member_id
        )
    }

    /// Tell admins a self-service signup is waiting for them.
    ///
    /// Call this once, at the moment the member first proves they own
    /// their email address and no payment step follows. Verification —
    /// not the signup POST — is the trigger because `/public/signup` is
    /// an unauthenticated cross-origin endpoint: notifying there would
    /// let anyone page every admin with addresses they don't own.
    ///
    /// Does nothing unless the member is still `Pending`; an account an
    /// admin already activated or suspended is not awaiting approval.
    pub fn notify_signup_awaiting_approval(&self, member: &Member) {
        if member.status != MemberStatus::Pending {
            return;
        }
        let name = single_line(&member.full_name, NAME_SHOWN_CHARS);
        let body = format!(
            "{} signed up and verified their email address. The account stays pending \
             until an administrator approves it.\n\n\
             Username: {}\n\n\
             Review it: {}",
            describe(member),
            single_line(&member.username, NAME_SHOWN_CHARS),
            self.member_admin_url(member.id),
        );
        self.integration_manager
            .enqueue(IntegrationEvent::AdminAlert {
                kind: NotificationKind::SignupAwaitingApproval,
                subject: format!("New signup awaiting approval: {}", name),
                body,
            });
    }

    /// Tell admins that `target` was granted or lost the admin role, and
    /// who did it. `target` is the member as they were before the
    /// change.
    pub(super) async fn notify_admin_role_changed(
        &self,
        actor_id: Uuid,
        target: &Member,
        granted: bool,
    ) {
        let actor = match self.member_repo.find_by_id(actor_id).await {
            Ok(Some(actor)) => describe(&actor),
            _ => "An administrator".to_string(),
        };
        let name = single_line(&target.full_name, NAME_SHOWN_CHARS);
        let (subject, sentence) = if granted {
            (
                format!("Admin access granted to {}", name),
                format!("{} granted admin access to {}.", actor, describe(target)),
            )
        } else {
            (
                format!("Admin access revoked from {}", name),
                format!("{} revoked admin access from {}.", actor, describe(target)),
            )
        };
        let body = format!(
            "{}\n\nIf this was not expected, review the audit log and the member's account: {}",
            sentence,
            self.member_admin_url(target.id),
        );
        self.integration_manager
            .enqueue(IntegrationEvent::AdminAlert {
                kind: NotificationKind::AdminRoleChanged,
                subject,
                body,
            });
    }
}
