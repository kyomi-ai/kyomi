# KYO-1011 evidence

Browser evidence from the locally built `kyomi-desktop` binary built from
`52cc1cf5` (base `32f495b4`); the final candidate is `91dc6dd3`, which differs
only by later error-path, cancellation/ordering, session-level outbox,
permission-gate narrowing, stale-resolved UI-message-id matching and
list-retry diagnostic/test fixes that do not change the captured pending,
resolved, return or reload card flows. The run used personal mode with an
isolated `HOME`, `DATA_DIR` and SQLite database. The real `acp_test_agent`
binary was configured as the selected custom agent in `DATA_DIR/acp/agents.json`
via a wrapper script that sets its scripted ACP behaviour. Playwright Chromium
ran headless at 1920x1080. A placeholder `ANTHROPIC_API_KEY` was set only
because ChatPage hides the chat input in personal mode when Kyomi has no LLM
key configured; local-agent turns never use it. An inactive datasource row was
inserted in the isolated SQLite database only so the chat input renders instead
of the connect-a-datasource empty state (the same provision step the KYO-1014
evidence run recorded).

## Files and what they show

- `pending-card.png`: a pending `Write notes file` permission card under the
  running assistant message, showing the agent's tool title, kind (`edit`),
  raw input, diff text, and its four ACP options (`Allow once`, `Always allow`,
  `Reject`, `Always reject`) as buttons.
- `resolved-state.png`: after clicking `Allow once`, the card is gone and the
  turn completed with `permission:selected:allow_onceDone after your answer.`
  (the agent echoed the selected option id).
- `returned-waiting-card.png`: after leaving the chat page to `/chats` and
  returning to the same chat, the still-pending card is shown again.
- `reloaded-waiting-card.png`: after a full browser reload on the same chat,
  the page called `list_local_agent_permissions` on mount (200 response in
  `run.log` with the pending request) and rendered the pending card again.
- `run.log`: Playwright run output, including all four mount/return/reload
  `list_local_agent_permissions` responses (flow 1 mount `200 []`, flow 2
  mount `200 []`, return `200 [pending 1545ed2a-...]`, reload
  `200 [pending 1545ed2a-...]`) and the completed flows, ending `EXIT:0`.
- `desktop.log`: desktop server log for the run: startup/Tauri noise,
  `send_chat_message` dispatches for both chats, the two
  `answer_local_agent_permission` requests (`request_id=dadf0f89-...` for
  `12ba54f3-...` and `request_id=1545ed2a-...` for `d173f87f-...`), and the
  WebSocket connect/disconnect lifecycle. It has no `list_local_agent_permissions`
  entries because that server function has no info-level log; the list
  responses are recorded only in `run.log`.
- `agent-permissions.log`: the test agent's record of the two selected answers
  (`allow_once`), proving the clicked option id reached the agent.

## Navigation used in the capture

- Flow 1: loaded `/chat`, sent a message, answered the card.
- Flow 2: left the chat by clicking the sidebar `Chats` link (in-app
  navigation to `/chats`), then returned to the chat URL with an in-app anchor
  click; `desktop.log` records the WebSocket disconnect/reconnect around those
  transitions.
- Flow 3: a full browser page reload on the returned chat URL, after which the
  mount-time `list_local_agent_permissions` call returned the pending request
  and the card reappeared.

## Observations and limitations and disclosures

- The wrapper script, `agents.json`, Playwright `run.cjs`, SQLite database and
  ACP startup records are harness files and are not in this commit; only this
  `kyo-1011/` directory is on the `kyo-1011-evidence` branch.
- The browser run covers the card's pending and resolved states and the
  return/reload listing path; Stop, chat delete, crash, turn-end and
  StoppedByKyomi timeline resolution are covered by the real-test-agent
  integration tests in `crates/kyomi-acp/tests/host/permissions.rs`, not by
  these screenshots.
- In `returned-waiting-card.png` and `reloaded-waiting-card.png` the pending
  card appears above the user message. That matches the base chat projection's
  `projection_time` ordering, not evidence tampering.
- `reloaded-waiting-card.png` has no `Asked: Write notes file` timeline header:
  the base tracker runs with `incremental_flush: None` for local-agent turns,
  so the in-progress permission event is persisted only when the turn
  completes; the card itself is present from the mount-time list response.
- `run.log` includes browser-console `401 (Unauthorized)` lines from the
  expected unauthenticated refresh probe and `desktop.log` includes Tauri's
  benign `asset not found: index.html` startup line; neither affects the
  captured flows.
