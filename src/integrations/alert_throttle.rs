//! Rate limit for admin alerts that a caller with no account can set
//! off at will (see [`NotificationKind::is_throttled`]).
//!
//! Such a kind is delivered at most once per window. Alerts arriving
//! inside the window are counted and dropped, and the next one delivered
//! says how many were. Without this, every forged request at an
//! unauthenticated endpoint became one email per admin and one Discord
//! post.
//!
//! In-memory and per process, like the rate limiters: a restart forgets
//! the window, which costs one extra alert.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::{domain::NotificationKind, integrations::IntegrationEvent};

pub const ADMIN_ALERT_WINDOW: Duration = Duration::from_secs(10 * 60);

struct Slot {
    delivered_at: Instant,
    suppressed: u32,
}

pub struct AlertThrottle {
    window: Duration,
    slots: Mutex<HashMap<NotificationKind, Slot>>,
}

impl AlertThrottle {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// `event` as it should be delivered at `now`, or `None` when it is
    /// suppressed. Everything but an admin alert of a throttled kind
    /// passes through untouched.
    pub fn admit(&self, event: IntegrationEvent, now: Instant) -> Option<IntegrationEvent> {
        let IntegrationEvent::AdminAlert {
            kind,
            subject,
            body,
        } = event
        else {
            return Some(event);
        };
        if !kind.is_throttled() {
            return Some(IntegrationEvent::AdminAlert {
                kind,
                subject,
                body,
            });
        }

        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let suppressed = match slots.get_mut(&kind) {
            Some(slot) if now.duration_since(slot.delivered_at) < self.window => {
                slot.suppressed = slot.suppressed.saturating_add(1);
                tracing::warn!(
                    "Admin alert '{}' ({}) suppressed: one was already sent in the last {} minutes",
                    subject,
                    kind.key(),
                    self.window.as_secs() / 60,
                );
                return None;
            }
            Some(slot) => std::mem::take(&mut slot.suppressed),
            None => 0,
        };
        slots.insert(
            kind,
            Slot {
                delivered_at: now,
                suppressed: 0,
            },
        );
        drop(slots);

        let body = if suppressed == 0 {
            body
        } else {
            format!(
                "{}\n\n{} earlier alert{} of this kind {} not sent: at most one is sent every {} minutes.",
                body,
                suppressed,
                if suppressed == 1 { "" } else { "s" },
                if suppressed == 1 { "was" } else { "were" },
                self.window.as_secs() / 60,
            )
        };
        Some(IntegrationEvent::AdminAlert {
            kind,
            subject,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(kind: NotificationKind) -> IntegrationEvent {
        IntegrationEvent::AdminAlert {
            kind,
            subject: "subject".to_string(),
            body: "body".to_string(),
        }
    }

    fn body_of(event: Option<IntegrationEvent>) -> Option<String> {
        match event {
            Some(IntegrationEvent::AdminAlert { body, .. }) => Some(body),
            _ => None,
        }
    }

    const KIND: NotificationKind = NotificationKind::StripeWebhookRejected;

    #[test]
    fn one_alert_per_window_and_the_next_reports_the_suppressed_count() {
        let throttle = AlertThrottle::new(ADMIN_ALERT_WINDOW);
        let start = Instant::now();

        assert_eq!(
            body_of(throttle.admit(alert(KIND), start)).as_deref(),
            Some("body")
        );
        for seconds in [1, 60, 599] {
            let at = start + Duration::from_secs(seconds);
            assert!(throttle.admit(alert(KIND), at).is_none());
        }

        let next = body_of(throttle.admit(alert(KIND), start + ADMIN_ALERT_WINDOW)).unwrap();
        assert_eq!(
            next,
            "body\n\n3 earlier alerts of this kind were not sent: at most one is sent every 10 minutes."
        );

        let later = start + ADMIN_ALERT_WINDOW * 2;
        assert_eq!(
            body_of(throttle.admit(alert(KIND), later)).as_deref(),
            Some("body")
        );
    }

    #[test]
    fn a_single_suppressed_alert_is_counted_in_the_singular() {
        let throttle = AlertThrottle::new(ADMIN_ALERT_WINDOW);
        let start = Instant::now();
        throttle.admit(alert(KIND), start);
        throttle.admit(alert(KIND), start);

        let next = body_of(throttle.admit(alert(KIND), start + ADMIN_ALERT_WINDOW)).unwrap();
        assert!(next.ends_with(
            "1 earlier alert of this kind was not sent: at most one is sent every 10 minutes."
        ));
    }

    #[test]
    fn kinds_only_a_member_or_admin_can_cause_are_never_suppressed() {
        let throttle = AlertThrottle::new(ADMIN_ALERT_WINDOW);
        let now = Instant::now();
        for kind in NotificationKind::ALL {
            if kind.is_throttled() {
                continue;
            }
            for _ in 0..3 {
                assert_eq!(
                    body_of(throttle.admit(alert(kind), now)).as_deref(),
                    Some("body")
                );
            }
        }
    }
}
