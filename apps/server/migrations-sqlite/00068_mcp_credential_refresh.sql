-- KYO-1033: one token refresh at a time per stored MCP credential. The claim
-- names the refresh in flight and when it may be taken over; a failed refresh
-- leaves its claim with no expiry and why it failed, for the callers waiting.
ALTER TABLE mcp_connection_credentials ADD COLUMN refresh_claim TEXT;
ALTER TABLE mcp_connection_credentials ADD COLUMN refresh_claim_expires_at BIGINT;
ALTER TABLE mcp_connection_credentials ADD COLUMN refresh_failure TEXT;
