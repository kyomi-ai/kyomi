-- Remove the October personal-MCP privacy layer and per-tool grants.
ALTER TABLE chat_sessions DROP CONSTRAINT IF EXISTS personal_mcp_private_session;
DROP TRIGGER IF EXISTS personal_mcp_session_immutable ON chat_sessions;
DROP TRIGGER IF EXISTS personal_mcp_document_owner ON dashboards;
DROP TRIGGER IF EXISTS personal_mcp_collection_add ON collection_dashboards;
DROP TRIGGER IF EXISTS personal_mcp_collection_share ON collections;
DROP FUNCTION IF EXISTS personal_mcp_collection_privacy();
DROP FUNCTION IF EXISTS personal_mcp_immutable_privacy();
ALTER TABLE chat_sessions DROP COLUMN IF EXISTS personal_data_owner_id;
ALTER TABLE chat_sessions DROP COLUMN IF EXISTS personal_data_document_id;
DROP TABLE IF EXISTS personal_mcp_private_documents;
DROP TABLE IF EXISTS personal_mcp_private_contexts;
DROP TABLE IF EXISTS user_mcp_tool_grants;
DROP TABLE IF EXISTS user_mcp_tool_catalogs;
