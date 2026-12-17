# KYO-1009 evidence

KYO-1005 S4: store a chat's backend and dispatch local-agent turns.

- Branch: `jasadams/kyo-1009`
- Base: `cbb4ad95eafa7ddb00653eec538297c8c4bda282` (`origin/main`)
- Candidate: `ad8d581cc05221a9eceb0d52bdf49b4e5320384b`
- Commits: `1a1f7ddb`, `8b402c6b`, `ad8d581c`
- Ticket: KYO-1009. Design: kyomi-private `docs/architecture/ACP_DESKTOP_AGENTS.md` §6.1, §7, §8.

## Acceptance map (ticket -> code -> test)

1. **Migration parity; both databases get the column.**
   - `apps/server/migrations/20261216000000_chat_sessions_chat_backend.sql` and `apps/server/migrations-sqlite/00060_chat_sessions_chat_backend.sql`: `chat_sessions.chat_backend TEXT NULL`.
   - `schema_parity` 63/63 ok.

2. **Tests.**
   - **New chat with no host -> `chat_backend` NULL and today's path.**
     `ChatBackend::Kyomi` writes nothing into the context. `chat_service::a_new_chat_without_a_backend_stays_a_kyomi_chat`; `contract_chat_backend::a_kyomi_turn_with_no_host_is_accepted_with_no_backend_recorded` (column NULL, context has no `chat_backend` key); `contract_chat_backend::a_new_chat_with_no_host_uses_kyomis_backend_and_its_llm_gate`. Existing suites: `contract_mcp` 21, `kyomi-ui` 794, `kyomi-agent` 1509, `kyomi-auth` 1226 green.
   - **Host selecting agent A -> stored A, LLM gate skipped, no title generation, context carries backend.**
     `send_chat_message` in `crates/kyomi-ui/src/server_fns/chat.rs` + `ChatBackend` helper in `crates/kyomi-types/src/local_agent.rs`; `contract_chat_backend::a_new_chat_follows_the_hosts_selection_and_skips_the_llm_gate` (the server has no LLM keys, so success proves the gate skip; decrypts the stored submission to check the context); `should_generate_title` unit test (title only for the first turn of a Kyomi chat).
   - **Existing session keeps its stored backend when the selection changed.**
     `contract_chat_backend::an_existing_chat_keeps_its_backend_when_the_selection_changes`; `chat_service::a_later_turn_never_rewrites_the_stored_backend` (both submissions carry agent-a); `contract_chat_backend::retrying_a_new_chat_request_after_the_selection_changed_is_a_duplicate_not_a_conflict`.
   - **Sync bootstrap/delta/live snapshot carry `chat_backend`.**
     `chat_service::a_session_created_with_a_backend_stores_it_and_every_producer_carries_it` (live snapshot, `list_sessions_for_sync`, sync-log delta row, `get_user_sessions` list item).
   - **Worker with a local-agent submission and no host -> Failed + `DesktopOnly` metadata.**
     `durable_chat::a_local_agent_chat_without_a_host_fails_as_desktop_only`.
   - **Worker with a test host -> `run_turn` called, success/failure metadata stored, `StoppedByKyomi` never stored.**
     `durable_chat::a_local_agent_turn_runs_on_the_host_and_stores_success_metadata`; `durable_chat::a_local_agent_failure_stores_its_error_kind`; `durable_chat::stopped_by_kyomi_is_never_stored_as_local_agent_error`; `durable_chat::stopping_a_local_agent_turn_drops_the_host_future_and_cancels_the_run` (waits for the drop before worker shutdown).
   - **`ChatMessageItem.local_agent_error` round-trips.**
     `kyomi-ui` `local_agent_error_tests` (3, `ssr` feature); `chat_complete` frame carries `local_agent_error`.

3. **`SCHEMA_HASH` bumped.**
   `crates/kyomi-ui/src/cache/db.rs`: `2026-09-26-v8-message-status` -> `2026-12-16-v9-chat-backend`.

4. **Clippy clean in all three configurations, no suppressions/flags/fallbacks.**
   `scripts/preflight-clippy.sh` clean after the rebase to `cbb4ad95`; desktop check ok; no suppressions added. `cargo metadata --locked` ok; `Cargo.lock` unchanged.

## Migration claim

Claimed at `cbb4ad95`: PostgreSQL `20261216000000_chat_sessions_chat_backend.sql`, SQLite `00060_chat_sessions_chat_backend.sql`.

Checked across all local and remote branches (`git log --all --diff-filter=A --name-only -- apps/server/migrations-sqlite` and `git ls-tree` on every ref) and `gh pr list --state open` (no open PRs). No other branch or open PR claims either number. KYO-1006 (PR #721) is merged and adds no migration; KYO-1021 (`jasadams/kyo-1021`) only touches `apps/server/src/routes/mcp.rs`.

## Reviews

All three lenses were fresh read-only `delivery-reviewer` subagents; reviews were static (no cargo) because the machine was build-limited. Local tests were run by the implementation session.

- **Correctness and acceptance** — `agent-a889ac713606c33ea` (Claude Sonnet 5.5), base `738339f5`, candidate `6b0f6d6d`: PASS_WITH_CONDITIONS. Findings: add the no-title-generation assertion for a local-agent new chat, and an accepted-Kyomi-turn NULL/no-context assertion for the no-host case. Both added in `8b402c6b` (`contract_chat_backend` and `should_generate_title` unit test).
- **Lifecycle and state** — `agent-a35056381b55aa5cc`, base `738339f5`, candidate `6b0f6d6d`: PASS_WITH_CONDITIONS. Findings: `run_turn` teardown contract + test; stored backend authoritative for existing sessions from the service side (closes the pre-authorisation backend oracle and makes retried new-chat requests identical). Fixed in `8b402c6b`. Targeted delta re-review `agent-ae2bd633bd3accb2f` on `6b0f6d6d..8b402c6b`: production fixes verified correct; FAIL on one major finding — the Stop test also passed if Stop never dropped the host future. Fixed in `ad8d581c`: the test waits for the host future to drop before worker shutdown, then asserts the cancelled run. Coordinator final audit of `cbb4ad95..ad8d581c`: MERGE-READY, no blocking findings.
- **Integration, reuse and simplification** — `agent-ab2bae89dff313340`, base `738339f5`, candidate `6b0f6d6d`: PASS_WITH_CONDITIONS. Findings: two swallowed serde errors (`write_into_context`, `chat_complete`) replaced with `json!` in `8b402c6b`. Declined: dropping `#[serde(default)]` on the two new UI fields (protects a rolling deploy with a stale WASM client); merging `chat_complete` into `deliver_response` (behaviour identical); making `prepare_chat_dispatch` the only backend reader (done for existing sessions).

## Agreed deviation

The ticket text says `create_session_with_id` writes `chat_backend` on the new-session path, but a real chat turn creates the session in the durable submit (`crates/kyomi-auth/src/conversation_events/lifecycle.rs`), not via `create_session_with_id` (used only by the `skip_ai` path). With the coordinator's agreement the column is written in both, through one `ChatBackend` helper (`ChatBackend::from_context`), and each write is covered by a test that fails if removed.

## CI
PR #726, head `ad8d581cc05221a9eceb0d52bdf49b4e5320384b`: all 8 checks pass (run https://github.com/kyomi-ai/kyomi/actions/runs/50165701941):
- Clippy (46m50s)
- Dependency Audit (20s)
- Lint Suppression Policy (16s)
- Migration Schema Parity (1m46s)
- SSR Contract Tests (19m19s)
- Trivy Security Scan (21s)
- Windows compile check (kyomi-acp) (4m18s)
- Worktree Lifecycle & Script Self-Tests (1m18s)

At report time `mergeStateStatus` is CLEAN and `mergeable` is MERGEABLE; `origin/main` is unchanged at `cbb4ad95eafa7ddb00653eec538297c8c4bda282` and PR #726 is the only open PR; no branch or open PR claims `00060` or `20261216000000`.
