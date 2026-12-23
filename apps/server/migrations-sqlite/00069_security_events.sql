-- KYO-1044: failed logins and refused requests, so the operator can be told
-- when someone is attacking. Times are whole seconds since the Unix epoch,
-- taken from the database clock so every replica agrees.
CREATE TABLE auth_failures (
    failure_id    TEXT NOT NULL PRIMARY KEY,
    occurred_at   INTEGER NOT NULL,
    method        TEXT NOT NULL,
    reason        TEXT NOT NULL,
    ip_address    TEXT NOT NULL,
    country_code  TEXT,
    user_id       TEXT,
    unknown_email BOOLEAN NOT NULL
);
CREATE INDEX idx_auth_failures_occurred_at ON auth_failures (occurred_at);

CREATE TABLE refused_requests (
    ip_address    TEXT NOT NULL,
    minute_start  INTEGER NOT NULL,
    request_count INTEGER NOT NULL,
    PRIMARY KEY (ip_address, minute_start)
);
CREATE INDEX idx_refused_requests_minute_start ON refused_requests (minute_start);

-- One row: which replica is evaluating and sending alerts right now.
CREATE TABLE security_alert_lease (
    name       TEXT NOT NULL PRIMARY KEY,
    holder     TEXT NOT NULL,
    expires_at INTEGER NOT NULL
);

-- When each alert condition was last delivered on each channel.
CREATE TABLE security_alerts_sent (
    alert_key TEXT NOT NULL,
    channel   TEXT NOT NULL,
    sent_at   INTEGER NOT NULL,
    PRIMARY KEY (alert_key, channel)
);
