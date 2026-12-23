-- One row per tool call of a batch-mode watch run that acts outside Kyomi,
-- written before the call is made. (execution_id, call_index, tool_position) is
-- the position of the call in the run: the model call that asked for it and its
-- place in that response. A resumed run finds the row and does not call again;
-- it gets result_encrypted, or is told the outcome is not known. Same lifetime
-- as watch_batch_calls.
CREATE TABLE IF NOT EXISTS watch_batch_tool_calls (
    execution_id integer NOT NULL REFERENCES watch_executions(id) ON DELETE CASCADE,
    call_index integer NOT NULL,
    tool_position integer NOT NULL,
    result_encrypted text,
    submitted_at timestamp with time zone NOT NULL DEFAULT now(),
    completed_at timestamp with time zone,
    PRIMARY KEY (execution_id, call_index, tool_position)
);
