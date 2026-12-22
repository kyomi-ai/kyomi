-- KYO-1042: MCP sign-in moves onto the workspace connection tables.
-- A sign-in's row now stays until the credential is written, so a claimed row
-- marks a code exchange in progress and cannot be claimed again.
ALTER TABLE mcp_auth_transactions ADD COLUMN claimed BOOLEAN NOT NULL DEFAULT FALSE;

-- The user-owned connection model it replaces. Children first.
DROP TABLE user_mcp_auth_transactions;
DROP TABLE user_mcp_workspace_enablements;
DROP TABLE user_mcp_secrets;
DROP TABLE user_mcp_connections;
