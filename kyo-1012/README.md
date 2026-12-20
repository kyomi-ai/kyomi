# KYO-1012 browser proof evidence

Candidate revision: `f4811ac3780a92ec50e874747ee5d5f57c885e93`
(`jasadams/kyo-1012`, base `d5670335ff0fde2511ec4ce5346b06922737773b`).
Evidence run: 2026-12-20 19:41–19:47 UTC (local 2026-12-21).

This directory is the browser-proof evidence for KYO-1012 (KYO-1005 S7):
Playwright Chromium against the locally built desktop app's embedded Kyomi
server (`http://localhost:3000`) for both **OpenCode** (`opencode acp`) and
**Claude Code** (`claude-agent-acp`).

## Method

- The desktop binary was built from the candidate revision:
  - UI WASM: `cd crates/kyomi-ui && AR_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/llvm-ar trunk build --locked`
    (`wasm-dev` profile; the `AR_...` value is a local Homebrew-LLVM
    environment setting only — no repo change).
  - Native app: `cargo build --locked -p kyomi-desktop`.
- Playwright is headless Chromium (Playwright bundled Chromium) launched with
  `--use-mock-keychain --password-store=basic` at a 1920×1080 viewport, per the
  ticket. It navigates the real server, screenshots the real UI, and reads the
  app's SQLite database and process table (`ps`, Node's `node:sqlite`) for
  assertions. Nothing in the Kyomi server, UI or API was mocked.
- Each run used an isolated `HOME=/tmp/kyo1012-proof/home` and
  `DATA_DIR=/tmp/kyo1012-proof/data`, so the maintainer's normal Kyomi data and
  settings were not touched. The app ran in desktop personal mode (it
  auto-provisioned its local user/workspace).
- The final run has **no `LLM_API_KEY` and no `ANTHROPIC_API_KEY`** in the
  launch environment, matching a normal desktop user who chats through an
  existing agent subscription without configuring Kyomi's own model provider.
  (An earlier exploratory run used a placeholder key; that variable was
  removed before this evidence run.)
- A local PostgreSQL development cluster on `127.0.0.1:5434`, database
  `kyomi_proof`, with a seeded `public.sales` table (region, quarter, revenue),
  was connected through Kyomi's real `create_datasource_modal...` server
  endpoint as the dev datasource `Proof Sales` (`proof-sales`). The local
  development credentials are not sensitive and are not present in the
  evidence files.
- OpenCode v2.6.3 was run with an isolated `~/.config/opencode/opencode.jsonc`
  derived from the installed config (model/provider settings kept; unrelated
  MCP/plugin entries removed), pointed at a local llama-server OpenAI-compatible
  endpoint (`qwen4`, `http://127.0.0.1:8080/v1`). Its `permission` config sets
  `bash`, `edit` and `webfetch` to `ask`, so the shell-tool permission flow
  reaches Kyomi. Its local auth file was copied only into the temporary isolated
  home; no credential is included in this evidence.
- Claude Code was run through `@agentclientprotocol/claude-agent-acp` 0.118.1
  (global npm install, approved by the coordinator), with an isolated
  `~/.claude/settings.json`:
  `{"permissions":{"defaultMode":"default","allow":["mcp__kyomi"]}}` and an
  automatically created `.claude.json` onboarding flag. It authenticated with
  the maintainer's existing local Claude login via a temporary symlink to the
  macOS login keychain; no credential is included in this evidence. The
  `mcp__kyomi` allow entry lets Claude Code call Kyomi's MCP tools during a
  turn that continues while the user has left the chat page; shell commands
  still require interactive permission and exercise the allow/deny proof.
- The permission proofs use real shell commands with a unique marker filename
  in the chat's agent work directory. Allowing must create the file; denying
  must leave it absent. The `ps` proofs capture the desktop process tree while
  the agent is waiting on a permission request, then after Stop / deleting the
  chat / quitting the app, including a direct `ps -p` check of every captured
  PID.
- The leave-chat-mid-turn turn asks for a prose answer without tool calls, so
  it keeps running while the browser is on `/chats` and completes there without
  waiting on a permission prompt that would need UI interaction.

## Known evidence notes / limitations

- This exercises the desktop app's server in Chromium, as the ticket specifies,
  not the Tauri window itself, and it is a debug/dev build rather than a
  release bundle.
- OpenCode's denied shell action reports the turn status as `error` ("The agent
  stopped the turn."); Claude Code reports `complete` with the denied tool
  result. In both cases the denied marker file is absent.
- A pre-existing SQLite-desktop catalog indexing warning (`pgvector embeddings
  are not supported on SQLite`) appears in `desktop.log`; the catalog row was
  cached and the agents successfully used Kyomi's live MCP catalog/query tools
  against PostgreSQL.
- Pre-existing OpenCode user processes were running on the machine before this
  proof; the `ps` evidence filters strictly to the proof desktop process tree
  and its captured PIDs.
- Evidence text preserves local absolute paths and session IDs for auditability.
  No API keys, tokens, passwords or environment values are included; the
  temporary custom-agent value was verified absent in plaintext on disk.

## Evidence map

### OpenCode (`opencode/`)

- Selection + restart persistence: `opencode-settings-default-kyomi.png`,
  `opencode-settings-opencode-selected.png`,
  `opencode-settings-opencode-after-restart.png`,
  `opencode-agents-after-restart.json`,
  `opencode-settings-kyomi-selected.png`,
  `opencode-settings-kyomi-after-restart.png`,
  `opencode-agents-kyomi-after-restart.json`.
- Custom agent add / masked edit / delete:
  `opencode-custom-agent-flow.txt` and the four
  `opencode-settings-custom-agent-*.png` screenshots.
- Data question, Kyomi tool calls and rendered chart:
  `opencode-data-question.txt`,
  `opencode-data-question-tools-and-chart.png`,
  `opencode-thinking-panel-top.png`, `opencode-thinking-panel-bottom.png`.
- Permission allow/deny:
  `opencode-permission-allow.txt`,
  `opencode-permission-deny.txt`, and the corresponding
  `opencode-permission-{allow,deny}-{card,result}.png` screenshots.
- Leave chat mid-turn: `opencode-leave-chat-mid-turn.txt`,
  `opencode-left-chat-mid-turn-away.png`,
  `opencode-leave-chat-return-answer.png`.
- Stop / delete / quit with `ps`:
  `opencode-stop-mid-turn-ps.txt`, `opencode-delete-mid-turn-ps.txt`,
  `opencode-quit-mid-turn-ps.txt`, plus the Stop and delete screenshots.
- Run and app logs: `opencode/run.log`, `opencode/desktop.log`.

### Claude Code (`claude/`)

- Selection + restart persistence:
  `claude-settings-claude-code-selected.png`,
  `claude-settings-claude-code-after-restart.png`,
  `claude-agents-after-restart.json`.
- Existing OpenCode chat keeps its backend and label while Claude Code is
  selected for new chats:
  `claude-existing-opencode-chat-keeps-answering-with-opencode.png`,
  `claude-existing-opencode-chat.txt`.
- Data question, Kyomi tool calls and rendered chart:
  `claude-data-question.txt`,
  `claude-data-question-tools-and-chart.png`,
  `claude-thinking-panel-top.png`, `claude-thinking-panel-bottom.png`.
- Permission allow/deny:
  `claude-permission-allow.txt`,
  `claude-permission-deny.txt`, and the corresponding
  `claude-permission-{allow,deny}-{card,result}.png` screenshots.
- Leave chat mid-turn: `claude-leave-chat-mid-turn.txt`,
  `claude-left-chat-mid-turn-away.png`,
  `claude-leave-chat-return-answer.png`.
- Stop / delete / quit with `ps`:
  `claude-stop-mid-turn-ps.txt`, `claude-delete-mid-turn-ps.txt`,
  `claude-quit-mid-turn-ps.txt`, plus the Stop and delete screenshots.
- Run and app logs: `claude/run.log`, `claude/desktop.log`.

## Result summary

Both stages exited 0. For both agents the saved selection survived an app
restart; the data question produced a chart and a thinking panel naming the
Kyomi tool calls; allow/deny affected the marker files as described; leaving
the chat mid-turn showed the assistant status `in_progress` on departure and
`complete` while away, with the answer on return; and Stop, deleting the chat
mid-turn, and quitting the app each left none of the captured desktop/agent
processes alive.
