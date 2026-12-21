-- Remove the October personal-MCP privacy layer and per-tool grants.
-- SQLite refuses to drop a column a trigger references, so the chat_sessions
-- triggers go before the columns.
DROP TRIGGER IF EXISTS personal_mcp_private_session;
DROP TRIGGER IF EXISTS personal_mcp_private_session_insert;
DROP TRIGGER IF EXISTS personal_mcp_session_immutable;
DROP TRIGGER IF EXISTS personal_mcp_collection_add;
DROP TRIGGER IF EXISTS personal_mcp_collection_move;
DROP TRIGGER IF EXISTS personal_mcp_collection_share;
DROP TRIGGER IF EXISTS personal_mcp_document_owner;
ALTER TABLE chat_sessions DROP COLUMN personal_data_owner_id;
ALTER TABLE chat_sessions DROP COLUMN personal_data_document_id;
DROP TABLE IF EXISTS personal_mcp_private_documents;
DROP TABLE IF EXISTS personal_mcp_private_contexts;
DROP TABLE IF EXISTS user_mcp_tool_grants;
DROP TABLE IF EXISTS user_mcp_tool_catalogs;
