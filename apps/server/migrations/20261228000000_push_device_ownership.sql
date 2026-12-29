-- KYO-1058: a push subscription belongs to one person and one sign-in session.
--
-- Existing rows are removed: the app could not register a device before this
-- change, and a row with no session could never be ended by signing out.
DELETE FROM push_subscriptions;

-- One browser endpoint is one person's.
ALTER TABLE push_subscriptions DROP CONSTRAINT push_subscriptions_user_id_endpoint_key;
ALTER TABLE push_subscriptions ADD CONSTRAINT push_subscriptions_endpoint_key UNIQUE (endpoint);

-- The sign-in session that registered the device; revoking it removes the row.
ALTER TABLE push_subscriptions ADD COLUMN session_family_id VARCHAR(100) NOT NULL;

-- A device leaves when its push service says it is gone, not by failure count.
ALTER TABLE push_subscriptions DROP COLUMN failure_count;
