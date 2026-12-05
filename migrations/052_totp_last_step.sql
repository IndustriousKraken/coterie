-- The last TOTP time step (unix seconds / 30) accepted for the member.
--
-- A code stays mathematically valid for about 90 seconds (its own step
-- plus one of clock skew either side). Without a record of what was
-- already accepted, a code seen once — over a shoulder, on a phishing
-- page — could be presented again inside that window. Verification now
-- accepts a code only if its step is newer than this value and stores
-- the step in the same statement (RFC 6238 section 5.2).
--
-- NULL: nothing accepted yet. Cleared when 2FA is disabled.

ALTER TABLE members ADD COLUMN totp_last_step INTEGER;
