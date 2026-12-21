# KYO-1029 desktop guided setup — proof evidence

Candidate revision: `428b3696badb600fbe8de2c393c5864721a0a9b3`
(`jasadams/kyo-1029`, base `6fb2b9c3325758d2b4077ad28a8c2146525122ae`).
Evidence run: 2026-12-21/22 local (refreshed from the final candidate).

## Browser proof (lines 1–9, 13)

Playwright headless Chromium (`--use-mock-keychain --password-store=basic`)
against the locally built desktop app binary's embedded Kyomi server
(`http://localhost:3000`), using isolated proof data directories and shell
environment fixtures. No Kyomi server, API or UI response was mocked.

- **Agent**: real `claude-agent-acp` with the machine's existing Claude Code
  login. For the not-installed, Node-missing and signed-out cases the proof
  shell/PATH or `CLAUDE_CONFIG_DIR` was isolated so the real Check path hit
  those states. `03` shows the real "Check again" re-capture after the agent
  became available.
- **Data**: real BigQuery ADC from the machine's `gcloud` login against
  a gcloud project with four tables in `integration_tests` (project IDs are not
  named in this README). The proof isolated
  `CLOUDSDK_CONFIG` to show the no-login message (`07`), then used the real ADC
  login with no quota project to reach the billing-project prompt (`08`) and
  selected a discovered billing project (`09`), then created `Proof BigQuery` (`10`, `11`).
- **Try it / completion**: starter question in a new chat (`12`), real Claude
  Code answer against `Proof BigQuery` (`13`), setup marked completed (`14`),
  root lands on `/dashboards` (`15`). `/settings/datasources?open=proof-bigquery`
  opens that datasource (`11b`).
- **Skip/resume and Settings entry**: completed item state survives a fresh
  launch (`15-resume-agent-done`, `16-relaunch-returns-setup-done`); dismissing
  setup skips the redirect (`17-dismissed-landing`) and Setup stays reachable
  from Settings (`18`, `19`).
- **Chat missing-provider link**: the chat missing-provider CTA points to
  `/setup#chat-agent` (`14-chat-missing-provider`, `14b-setup-chat-agent-from-chat`).
- **Offline**: launched through `sandbox-exec` with outbound network denied
  except localhost; the checklist loads (`20-offline-checklist`) and the agent
  Check and BigQuery validation report the network can't be reached rather than
  "not signed in" (`21-offline-agent-and-data`, `21b-offline-data-network`).

Screenshots are under `browser/`. Real GCP project identifiers in the
screenshots are redacted with dark boxes.

## Built macOS app (lines 10–12 and OAuth popups)

Captured from the built debug desktop app (`cargo build --locked -p kyomi-desktop`),
using the bundled Tauri shell page.

- **Mode choice / server validation**: mode choice (`20-mode-choice`); malformed
  URL rejected with a reason and not saved (`21-server-rejected`); non-Kyomi URL
  rejected with the HTTP reason and not saved (`22-server-not-kyomi`); valid
  local Kyomi server URL connects to the app (`23-remote-connected`).
- **Remote unreachable actions**: after stopping the server and relaunching,
  the shell page shows Retry, Change server and Use Kyomi on this Mac
  (`24-remote-unreachable`). Retry re-probes and reports the failure; Change
  server returns to the mode choice with the saved URL prefilled
  (`25-change-server`); Use Kyomi on this Mac saves personal mode, starts the
  local server and loads the app.
- **Startup failure**: unreadable `DATA_DIR` shows "Kyomi couldn't start" with
  the permission error, Retry and Open logs (`26-startup-error`); the log file
  exists at `~/Library/Logs/ai.kyomi.desktop/kyomi-desktop.log` and Open logs
  opened it. Retry re-ran startup and returned to the same error screen.
- **Switch mode**: Kyomi app menu shows "Switch mode…" (`27-switch-mode-menu`);
  choosing it resets mode and reopens the mode choice (`28-switch-mode-result`).
- **OAuth popup (coordinator-approved KYO-1029 scope)**: a popup opened from
  Settings → Data Sources → Connect Databricks creates a separate 500×600 Tauri
  window (`oauth-popup-open`). The Databricks test row was pointed at a
  redirect to the local callback error `probe`; the callback's
  `window.opener.postMessage` reached the opener (Settings toast and Connect
  button reset) and the popup closed itself (`oauth-popup-callback-postmessage`).
  Closing the popup manually while connecting triggers the monitor's
  cancellation recovery (`oauth-popup-cancelled`). The popup handler allows
  only same-origin `/api/v1/auth/oauth/{provider}/connect` and
  `/api/v1/auth/google-oauth/connect` URLs, adds no child capabilities, and
  preserves `window.opener`/postMessage via shared webview configuration.

Screenshots and the captured startup-error log are under `desktop/`.

## Evidence notes

- This is a debug/dev build, not a signed release bundle. Browser proof uses the
  embedded server in Chromium as the ticket specifies; lines 10–12 and OAuth
  popup proof use the Tauri window.
- The OAuth proof uses a local test datasource and external redirect targets
  (`example.com`, `postman-echo.com`) only to exercise popup open, callback
  postMessage, close and cancellation without real provider credentials. The
  blocked-popup fallback remains wired and covered by the existing OAuth-popup
  tests; with the handler, allowed OAuth connect URLs open instead of being
  denied.
