//! What a submission's lifecycle tells people: admins hear about a new,
//! withdrawn or re-opened proposal; the submitter hears about each
//! review decision.
//!
//! Everything here runs after the state change has been persisted and
//! is best-effort. Delivery happens on the background worker (see
//! `NotificationService`), so the member who pressed "Submit" is not
//! waiting on SMTP or Discord, and nothing in this file can fail or
//! undo the action it reports.
//!
//! The title is the member's own text and reaches an email subject and
//! a Discord message; it is reduced to one bounded line here, and each
//! channel escapes it for itself.

use chrono::{DateTime, Utc};

use crate::{
    domain::{Member, NotificationKind, Submission, SubmissionStatus, SubmissionVisibility},
    email::{
        self,
        templates::{SubmissionDecisionHtml, SubmissionDecisionText},
    },
    util::string::single_line,
};

use super::SubmissionService;

const TITLE_SHOWN_CHARS: usize = 120;
const NAME_SHOWN_CHARS: usize = 80;

/// A change to a submission made by its owner that admins hear about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnerChange {
    Withdrawn,
    Reopened,
}

/// Render the naive wall-clock an event or proposal carries, with the
/// zone it is meant in.
pub(super) fn format_wall_clock(start: DateTime<Utc>, timezone: &str) -> String {
    let zone = single_line(timezone, 60);
    let when = start.format("%A, %B %-d, %Y at %-I:%M %p");
    if zone.is_empty() {
        when.to_string()
    } else {
        format!("{} ({})", when, zone)
    }
}

fn visibility_label(visibility: SubmissionVisibility) -> &'static str {
    match visibility {
        SubmissionVisibility::Public => "Public",
        SubmissionVisibility::Members => "Members only",
    }
}

impl SubmissionService {
    async fn submitter(&self, submission: &Submission) -> Option<Member> {
        match self
            .member_repo
            .find_by_id(submission.submitter_member_id)
            .await
        {
            Ok(member) => member,
            Err(e) => {
                tracing::error!(
                    "Couldn't load the submitter of submission {} for a notification: {}",
                    submission.id,
                    e
                );
                None
            }
        }
    }

    fn submitter_line(member: Option<&Member>) -> String {
        match member {
            Some(m) => format!(
                "{} ({})",
                single_line(&m.full_name, NAME_SHOWN_CHARS),
                single_line(&m.email, 254)
            ),
            None => "A member".to_string(),
        }
    }

    fn admin_review_url(&self, submission: &Submission) -> String {
        self.notifications
            .url(&format!("/portal/admin/submissions/{}", submission.id))
    }

    pub(super) async fn notify_admins_created(&self, submission: &Submission) {
        let submitter = self.submitter(submission).await;
        let title = single_line(&submission.title, TITLE_SHOWN_CHARS);
        let preferred = submission
            .preferred_start
            .map(|start| format_wall_clock(start, &submission.timezone))
            .unwrap_or_else(|| "Not specified".to_string());
        let mut body = format!(
            "{} submitted a proposal.\n\n\
             Title: {}\n\
             Requested visibility: {}\n\
             Preferred time: {}\n",
            Self::submitter_line(submitter.as_ref()),
            title,
            visibility_label(submission.visibility_requested),
            preferred,
        );
        if let Some(minutes) = submission.duration_minutes.filter(|m| *m > 0) {
            body.push_str(&format!("Duration: {} minutes\n", minutes));
        }
        body.push_str(&format!(
            "\nReview it: {}",
            self.admin_review_url(submission)
        ));
        self.notifications.notify_admins(
            NotificationKind::SubmissionCreated,
            format!("New submission: {}", title),
            body,
        );
    }

    pub(super) async fn notify_admins_owner_change(
        &self,
        submission: &Submission,
        change: OwnerChange,
    ) {
        let submitter = self.submitter(submission).await;
        let title = single_line(&submission.title, TITLE_SHOWN_CHARS);
        let who = Self::submitter_line(submitter.as_ref());
        let (subject, sentence) = match change {
            OwnerChange::Withdrawn => (
                format!("Submission withdrawn: {}", title),
                format!("{} withdrew their proposal. No review is needed.", who),
            ),
            OwnerChange::Reopened => (
                format!("Submission re-opened: {}", title),
                format!(
                    "{} re-opened a proposal they had withdrawn. It is back in the review queue.",
                    who
                ),
            ),
        };
        let body = format!(
            "{}\n\nTitle: {}\n\nView it: {}",
            sentence,
            title,
            self.admin_review_url(submission)
        );
        self.notifications.notify_admins(
            NotificationKind::SubmissionReopenedOrWithdrawn,
            subject,
            body,
        );
    }

    /// Tell the submitter where their proposal now stands. `submission`
    /// is the saved row, so its status and reviewer note are the ones
    /// the member will see on their submission page.
    pub(super) async fn notify_submitter_of_decision(
        &self,
        submission: &Submission,
        scheduled_for: Option<&str>,
    ) {
        let (subject_lead, headline, detail) = match submission.status {
            SubmissionStatus::UnderReview => (
                "Your proposal is under review",
                "Your proposal is under review",
                "A reviewer has picked up your proposal. You'll hear from us again once a \
                 decision is made. It can no longer be edited while it is being reviewed.",
            ),
            SubmissionStatus::Accepted => (
                "Your proposal was accepted",
                "Your proposal was accepted",
                "Good news: your proposal has been accepted. It hasn't been given a date yet; \
                 we'll be in touch about scheduling.",
            ),
            SubmissionStatus::Scheduled => (
                "Your proposal was accepted and scheduled",
                "Your proposal is on the calendar",
                "Good news: your proposal has been accepted and scheduled.",
            ),
            SubmissionStatus::Declined => (
                "Your proposal was not accepted",
                "Your proposal was not accepted",
                "Thank you for sending this in. After review, it was not accepted this time.",
            ),
            SubmissionStatus::Submitted | SubmissionStatus::Withdrawn => return,
        };
        let Some(member) = self.submitter(submission).await else {
            return;
        };
        if member.email.trim().is_empty() {
            return;
        }

        let org_name = self.notifications.org_name().await;
        let title = single_line(&submission.title, TITLE_SHOWN_CHARS);
        let reviewer_note = submission
            .reviewer_note
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty());
        let submission_url = self
            .notifications
            .url(&format!("/portal/submissions/{}", submission.id));
        let html = SubmissionDecisionHtml {
            full_name: &member.full_name,
            org_name: &org_name,
            title: &title,
            headline,
            detail,
            scheduled_for,
            reviewer_note,
            submission_url: &submission_url,
        };
        let text = SubmissionDecisionText {
            full_name: &member.full_name,
            org_name: &org_name,
            title: &title,
            headline,
            detail,
            scheduled_for,
            reviewer_note,
            submission_url: &submission_url,
        };
        match email::message_from_templates(
            member.email.clone(),
            format!("{}: {}", subject_lead, title),
            &html,
            &text,
        ) {
            Ok(message) => {
                self.notifications
                    .email_member(NotificationKind::SubmissionDecision, message)
                    .await
            }
            Err(e) => tracing::error!(
                "Couldn't render the decision email for submission {}: {}",
                submission.id,
                e
            ),
        }
    }
}
