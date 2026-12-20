# KYO-1014 evidence

Browser evidence from the locally built `kyomi-desktop` binary built from the
KYO-1014 candidate at `34a73974` (base `ffe3030d`; final candidate `08ba3f62`
differs only by server/delete concurrency, lock-scope, migration-test and docs
fixes that do not change the captured UI/browser flows), in
personal mode with an
isolated `HOME` and SQLite `DATA_DIR`. The real `acp_test_agent` binary was
configured as custom agents in `DATA_DIR/acp/agents.json`; shell wrapper scripts
set the scripted ACP behaviour. Playwright Chromium ran headless at 1920x1080.
A placeholder `ANTHROPIC_API_KEY` was set only because the existing ChatPage
hides the chat input in personal mode when Kyomi has no LLM key configured;
local-agent turns do not use it and `send_chat_message` skips the LLM gate for
local-agent chats.

## Files and what they show

- `crash-error.png`: a crashed local agent's error bubble with **Restart agent**.
- `crash-restarted-answer.png`: after clicking **Restart agent** (a fresh agent
  process started) the next turn answers ("Recovered after restart").
- `auth-required.png`: an `auth_required` error bubble with the agent's Sign in
  auth method button ("Test login", aria-label "Sign in with Test login").
- `auth-signed-in-answer.png`: after clicking Sign in, the next turn answers on
  the same agent process ("Signed in and answered").
- `two-views-stop-view-one.png` / `two-views-stop-view-two.png`: two browser views
  of the same chat; view one presses Stop and both views show
  "Request cancelled by user.".
- `leaving-browser.txt` / `leaving-finished-in-background.png`: leaving the chat page
  via the sidebar, switching to a new chat, and remounting completed the background
  turn with the agent process reported alive.
- `delete-mid-turn-ps.txt` / `delete-mid-turn-chats.png`: deleting a chat mid-turn
  stops the agent process (`ps` before/after, no process left) and removes the work
  directory; the chat list shows no chats remaining after the cleanup.
- `run.log` / `desktop.log`: the Playwright run output and desktop server log for the
  same captured run (all sections completed; `run.log` final line is `EXIT:0`).

## Limitations and disclosures

- **Not standalone-reproducible.** The wrapper scripts, Playwright `run.cjs`, the
  support `DATA_DIR/agents.json`, the SQLite database and the ACP startup record
  files are not in this commit; only this `kyo-1014/` directory (13 files) is on the
  `kyo-1014-evidence` branch. The branch alone cannot reproduce the run.
- **Startup assertions.** The restart run reported `startups=2` and the sign-in flow
  reported `startups=1` (same process reused). Those counts are computed by the
  harness from ACP record files that are not committed. `run.log` prints those
  counts and `desktop.log` records the matching chat/agent requests, but the counts
  cannot be recomputed from the committed files alone.
- **Two-views screenshot discrepancy.** Both screenshots show
  "Request cancelled by user." after view one presses Stop, but they are not visually
  identical: view one shows the user message above the cancelled assistant message
  with sender "You", while view two shows the cancelled assistant message above the
  user message with sender labelled "Local User". The harness waited for a Stop
  control in view two and swallowed that wait timeout, so the screenshots do not prove
  view two displayed its own Stop control before cancellation; they only show view two
  received the cancellation. (Both views showing cancelled satisfies done-when 4, but
  this capture limitation is disclosed.)
- **Screenshots vs process/state proof.** Screenshots alone do not prove ordering,
  elapsed time or process state; `run.log`, `desktop.log` and the text files provide
  that corroboration. For the leaving flow, `leaving-browser.txt` contains
  harness-computed summary fields (URL, pid, run-state query result, startups count,
  `pid_alive_after_completion`, final text presence) from harness liveness checks, not
  a raw `ps` snapshot or raw DB dump; no raw leaving `ps` snapshot is committed.
- **Delete screenshot role.** `delete-mid-turn-chats.png` only shows the empty Chats
  page after the mid-turn chat was deleted; it does not by itself show the process or
  work directory. The real process/work-dir proof is `delete-mid-turn-ps.txt` (raw `ps`
  lines before/after with pid 78922 present before and no `acp_test_agent` process
  after, plus the harness-computed alive=false and work-dir-exists=false fields), with
  sequence context in `run.log` and `desktop.log`.
- **Benign log noise.** `run.log` contains repeated browser console
  `401 (Unauthorized)` lines during page navigation and ends `EXIT:0`. `desktop.log`
  contains a startup `tauri::manager: asset not found: index.html` line (the embedded
  frontend served via Vite/dev server path in this desktop run) and a benign catalog
  refresh warning (`Catalog refresh skipped ... No credentials available for catalog
  indexing` for the synthetic `Local Evidence DS` row). These are noise for these
  evidence flows, not failures of the captured run.
