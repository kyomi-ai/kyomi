# KYO-1019 browser evidence

Candidate: kyomi commit `3dca2829` on base `e71ecc44` (kyomi-ai/kyomi). The audited final code head `6380f1a6` and its doc/comment-only follow-up `59f18a4a` contain only review fixes, comments and documentation; they do not change the ADC flows captured here.

Method: the `KYOMI_MODE=personal` server binary built from this worktree
(`cargo build --locked --profile dev-server -p kyomi-server`) with its `crates/kyomi-ui/dist`
built by `trunk build`, driven by Playwright Chromium at 1920x1080 with
`--use-mock-keychain --password-store=basic`. That is the same embedded backend and frontend
the desktop app's personal mode runs; no Tauri window was opened.

1. `01-adc-form.png` — Add Datasource > BigQuery > Authentication Mode "Use this machine's
   Google credentials", help text and quota-project hint visible (billing project typed
   because this gcloud login has no quota project).
2. `02-adc-validated.png` — Validate & Discover Projects succeeded against the machine's real
   gcloud `authorized_user` ADC login (`~/.config/gcloud/application_default_credentials.json`).
3. `03-projects-listed.png` — the Billing Project dropdown lists the active projects the ADC
   login can see (four projects + custom entry).
4. `04-catalog-scope.png` — catalog scope selected to the one project (`kyomi-478404`) so the
   proof does not index unrelated projects.
5. `05-catalog-tree.png` — SQL Editor Catalog on the saved ADC datasource shows
   `kyomi-478404` > `integration_tests` > its four tables (`test_orders`, `test_products`,
   `test_user_orders`, `test_users`).
6. `06-query-success.png` — `SELECT 'adc-ok' AS adc_proof` returns `adc-ok` in the results grid
   through the saved ADC datasource.
7. `07-no-login-validate.png` — same saved datasource, server restarted with no ADC login
   (`CLOUDSDK_CONFIG` empty, `GOOGLE_APPLICATION_CREDENTIALS` unset,
   `GCE_METADATA_HOST=127.0.0.1:1`): Validate shows "No Google credentials were found on this
   computer. Run `gcloud auth application-default login`, then try again." with the checked
   locations.
8. `08-no-login-query.png` — a query on the same datasource shows the same
   "Run `gcloud auth application-default login`" message.
9. `09-expired-validate.png` — server restarted with `GOOGLE_APPLICATION_CREDENTIALS` pointing
   at a temporary `authorized_user` file carrying this machine login's client id/secret and a
   fake refresh token (Google answers `invalid_grant`): Validate shows
   "Your gcloud application-default login has expired or been revoked. Run
   `gcloud auth application-default login`, then try again."
10. `10-expired-query.png` — a query shows the same expired/revoked message.

`real-run.log`, `catalog-tree-run.log`, `no-login-run.log`, `expired-run.log` are the script
logs from those runs (the `PAGEERROR: Failed to fetch` is a pre-existing personal-mode page
load console error, not from the ADC flow; the query and Validate results succeeded).

Note: on SQLite personal mode, catalog indexing logs a pre-existing
`pgvector embeddings are not supported on SQLite` warning per table and records a failed
refresh status even though the table cache rows are written (the catalog tree above shows
them). This is unrelated to ADC; table rows are cached before the embedding step.
