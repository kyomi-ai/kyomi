-- KYO-1037: see the PostgreSQL migration 20261227000000.
CREATE TABLE IF NOT EXISTS watch_batch_tool_calls (
    execution_id INTEGER NOT NULL REFERENCES watch_executions(id) ON DELETE CASCADE,
    call_index INTEGER NOT NULL,
    tool_position INTEGER NOT NULL,
    result_encrypted TEXT,
    submitted_at TEXT NOT NULL DEFAULT (datetime('now')),
    completed_at TEXT,
    PRIMARY KEY (execution_id, call_index, tool_position)
);
