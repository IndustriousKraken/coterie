-- Incomplete drafts of the admin "new event" / "new announcement" forms.
--
-- A create submission that fails validation (or that the admin saves
-- unfinished on purpose) is kept here so the work is never lost. Drafts
-- deliberately do NOT live in `events` / `announcements`: no public or
-- member read path — public API, iCal, RSS, portal lists, reminders,
-- Discord, the public-site notifier, recurring materialization — reads
-- this table, so none of them can ever surface an unfinished item.
--
-- Not to be confused with an unpublished announcement, which is a real,
-- complete row in `announcements` that simply has no `published_at`.
CREATE TABLE IF NOT EXISTS admin_form_drafts (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('event', 'announcement')),
    -- Who first saved it. Drafts are shared by all admins and outlive
    -- the account that started them, hence SET NULL rather than CASCADE
    -- (a cascade would also strand the draft's uploaded image on disk).
    created_by TEXT REFERENCES members(id) ON DELETE SET NULL,
    -- The submitted field values exactly as typed, as JSON. Untrusted
    -- input: read leniently and escaped on the way back out. Never
    -- holds a CSRF token.
    form_json TEXT NOT NULL,
    -- An already-saved upload (`uploads/<uuid>.<ext>`) that belongs to
    -- the draft, or NULL.
    image_url TEXT,
    -- JSON array of the problems reported by the last attempt to create
    -- the item. Empty for a draft saved on purpose without submitting.
    errors_json TEXT NOT NULL DEFAULT '[]',
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_admin_form_drafts_kind
    ON admin_form_drafts(kind, updated_at);
