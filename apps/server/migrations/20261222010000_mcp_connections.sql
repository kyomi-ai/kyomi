-- KYO-1032: MCP connections a workspace admin defines, like datasources.
CREATE TABLE mcp_connections (
    connection_id TEXT NOT NULL PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    slug TEXT NOT NULL,
    endpoint TEXT NOT NULL,
    auth_kind TEXT NOT NULL CHECK (auth_kind IN ('none', 'bearer', 'oauth')),
    credential_mode TEXT NOT NULL CHECK (credential_mode IN ('shared', 'private')),
    UNIQUE (workspace_id, name),
    UNIQUE (workspace_id, slug)
);

-- One row per (connection, user) in private mode; one row with no user in shared mode.
CREATE TABLE mcp_connection_credentials (
    connection_id TEXT NOT NULL REFERENCES mcp_connections(connection_id) ON DELETE CASCADE,
    user_id TEXT REFERENCES users(user_id) ON DELETE CASCADE,
    encrypted_secret TEXT NOT NULL,
    needs_sign_in BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE UNIQUE INDEX idx_mcp_connection_credentials_shared
    ON mcp_connection_credentials(connection_id) WHERE user_id IS NULL;
CREATE UNIQUE INDEX idx_mcp_connection_credentials_user
    ON mcp_connection_credentials(connection_id, user_id) WHERE user_id IS NOT NULL;

-- State of a sign-in round trip.
CREATE TABLE mcp_auth_transactions (
    state_hash TEXT NOT NULL PRIMARY KEY,
    connection_id TEXT NOT NULL REFERENCES mcp_connections(connection_id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
    endpoint TEXT NOT NULL,
    issuer TEXT NOT NULL,
    resource TEXT NOT NULL,
    redirect_uri TEXT NOT NULL,
    encrypted_payload TEXT NOT NULL,
    expires_at BIGINT NOT NULL
);
CREATE INDEX idx_mcp_auth_transactions_connection ON mcp_auth_transactions(connection_id);
CREATE INDEX idx_mcp_auth_transactions_expiry ON mcp_auth_transactions(expires_at);
