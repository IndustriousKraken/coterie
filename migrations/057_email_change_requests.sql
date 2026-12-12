-- A member's request to move their account to a new email address. The
-- address is not theirs until they open the link mailed to it, so the
-- request waits here: the hash of that link's token, the address asked
-- for, and when the link stops working. `consumed_at` is set when the
-- link is used and when a later request or a completed change retires it.
CREATE TABLE email_change_requests (
    id TEXT PRIMARY KEY,
    member_id TEXT NOT NULL REFERENCES members(id) ON DELETE CASCADE,
    new_email TEXT NOT NULL COLLATE NOCASE,
    token_hash TEXT NOT NULL UNIQUE,
    expires_at DATETIME NOT NULL,
    consumed_at DATETIME,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX idx_email_change_requests_member ON email_change_requests(member_id);
CREATE INDEX idx_email_change_requests_expires ON email_change_requests(expires_at);
