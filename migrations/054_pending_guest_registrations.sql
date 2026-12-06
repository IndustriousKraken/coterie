-- Guest registrations waiting for the address they name to confirm.
--
-- POST /public/events/:id/register and POST /public/series/:id/enroll
-- used to claim a seat (and, for a paid event, open a Checkout session)
-- for whatever email the caller typed. They now store a row here and
-- mail that address a link; the seat is claimed only when the link is
-- opened and confirmed. Until then nothing is held and nothing about the
-- address is disclosed.
--
-- token_hash is the SHA-256 of the emailed token, the same scheme as
-- password_reset_tokens: the plaintext exists only in the email. A row
-- is single-use (consumed_at) and short-lived (expires_at, 60 minutes).
--
-- Exactly one of event_id / series_id is set: a registration is for one
-- event or for one class. created_at is what the per-address cap on
-- confirmation emails counts, hence the index on (guest_email, created_at).

CREATE TABLE pending_guest_registrations (
    id           TEXT PRIMARY KEY,
    token_hash   TEXT NOT NULL UNIQUE,
    event_id     TEXT REFERENCES events(id) ON DELETE CASCADE,
    series_id    TEXT REFERENCES event_series(id) ON DELETE CASCADE,
    guest_name   TEXT NOT NULL,
    guest_email  TEXT NOT NULL,
    created_at   DATETIME NOT NULL,
    expires_at   DATETIME NOT NULL,
    consumed_at  DATETIME,
    CHECK ((event_id IS NULL) <> (series_id IS NULL))
);

CREATE INDEX idx_pending_guest_registrations_email
    ON pending_guest_registrations(guest_email COLLATE NOCASE, created_at);
CREATE INDEX idx_pending_guest_registrations_expires
    ON pending_guest_registrations(expires_at);
