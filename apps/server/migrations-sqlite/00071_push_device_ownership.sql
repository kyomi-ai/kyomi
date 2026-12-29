-- KYO-1058: a push subscription belongs to one person and one sign-in session.
--
-- Existing rows are removed: the app could not register a device before this
-- change, and a row with no session could never be ended by signing out.
-- SQLite cannot change a unique constraint, so the table is rebuilt.
DROP TABLE push_subscriptions;

CREATE TABLE push_subscriptions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    -- One browser endpoint is one person's.
    endpoint TEXT NOT NULL UNIQUE,
    p256dh TEXT NOT NULL,
    auth TEXT NOT NULL,
    user_agent TEXT,
    device_label TEXT,
    -- The sign-in session that registered the device; revoking it removes the row.
    session_family_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_used_at TEXT
);

CREATE INDEX idx_push_subs_user ON push_subscriptions(user_id);
