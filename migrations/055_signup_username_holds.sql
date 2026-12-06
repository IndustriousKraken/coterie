-- A signup naming an already-registered email creates nothing, but the
-- username it asked for must then read as taken to later signups, as it
-- would had an account been created. Without the hold, a second signup
-- reusing that username tells the caller whether the first email was new.
CREATE TABLE signup_username_holds (
    username TEXT NOT NULL COLLATE NOCASE PRIMARY KEY,
    email TEXT NOT NULL COLLATE NOCASE,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
