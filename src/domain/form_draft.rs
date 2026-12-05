use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Which admin "new" form a draft belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormDraftKind {
    Event,
    Announcement,
}

impl FormDraftKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FormDraftKind::Event => "event",
            FormDraftKind::Announcement => "announcement",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "event" => Some(FormDraftKind::Event),
            "announcement" => Some(FormDraftKind::Announcement),
            _ => None,
        }
    }
}

/// An unfinished submission of an admin "new" form, kept so the work is
/// not lost. It is NOT an event or an announcement: nothing outside the
/// admin draft pages reads one.
#[derive(Debug, Clone)]
pub struct FormDraft {
    pub id: Uuid,
    pub kind: FormDraftKind,
    /// `None` once the member who started it has been deleted.
    pub created_by: Option<Uuid>,
    pub created_by_name: Option<String>,
    /// The submitted field values as JSON, exactly as stored. Untrusted:
    /// whoever reads it parses leniently and escapes on output.
    pub form_json: String,
    /// An upload already on disk that belongs to this draft.
    pub image_url: Option<String>,
    /// What the last attempt to create the item reported. Empty for a
    /// draft saved on purpose without submitting.
    pub errors: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The part of a draft a submission replaces.
#[derive(Debug, Clone)]
pub struct FormDraftContent {
    pub form_json: String,
    pub image_url: Option<String>,
    pub errors: Vec<String>,
}

/// How many drafts of each kind exist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FormDraftCounts {
    pub events: i64,
    pub announcements: i64,
}

impl FormDraftCounts {
    pub fn total(self) -> i64 {
        self.events + self.announcements
    }
}
