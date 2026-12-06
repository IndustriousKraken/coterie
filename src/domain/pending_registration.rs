use chrono::{DateTime, Utc};
use uuid::Uuid;

/// What a guest asked to be registered for: one event, or a pass to a
/// whole class (an event series).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationTarget {
    Event(Uuid),
    Class(Uuid),
}

/// A guest registration that has been requested but not confirmed from
/// the address it names. It holds no seat and no place; confirming it is
/// what claims one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRegistration {
    pub id: Uuid,
    pub target: RegistrationTarget,
    pub guest_name: String,
    pub guest_email: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}
