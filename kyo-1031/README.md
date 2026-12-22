# KYO-1031 ChartML 6.0.x — proof evidence

Candidate revision: `553e06f759145950ecd8271cfe01aaf81c5ce54c` (`jasadams/kyo-1031`, base
`5384e471` KYO-1032).
Evidence run: 2026-12-22 local. Dashboard viewer, chart builder preview, chat
chart, PDF export, and MCP chart app were re-captured at the final candidate;
the alert email image is from the earlier `8a1013b3` capture (alert caption
removal unchanged; server component handling added in the final follow-up).

## Resolved versions

- Root workspace (`Cargo.toml` / `Cargo.lock`): `chartml-core`,
  `chartml-render`, `chartml-leptos`, `chartml-datafusion`, and all five
  `chartml-chart-*` crates resolve to **6.0.0** from crates.io.
  `cargo metadata --locked` exits 0. No `[patch.crates-io]` is present in the
  repository or in the local Cargo config.
- MCP chart app (`apps/mcp-chart-app-wasm/Cargo.toml` / `Cargo.lock`):
  `chartml-core` and `chartml-leptos` (and their locked renderer crates) resolve
  to **6.0.0** from crates.io. `cargo metadata --locked` exits 0.
- `chartml-forecast` remains **5.0.1** as a transitive dependency of
  `chartml-datafusion 6.0.0`: crates.io has no 6.0.x release of
  `chartml-forecast` (5.0.1 is the latest), so it cannot be moved to 6.0.x.

## Stored dev dashboard validation

Validated the stored dev dashboard row `dash_kyo989_wide_table`
("KYO-989 wide table") read-only from the `kyomi` dev database. The row was not
modified: its content checksum and `updated_at` are identical before and after
validation. See `stored-dashboard-validation.txt` for the captured output:
**PASS — schema validation: 0 error(s); 1 ChartML block; block 1: PASS (visualize.type=table). The stored row is byte-identical before and after (`md5(content)=46e9818fa074f0ed699281f4a034ac5f`, `updated_at=2026-11-24 21:44:38.848477+00`).**

The dev database holds one stored dashboard, so this check alone says little
about production dashboards.

## Six proof surfaces — chart title shown exactly once

All screenshots are under `browser/`. Each surface was checked in the real
built UI/API against the local dev server built from this worktree on port
3231 (not the shared dev server), with no mocked API responses.

1. **Dashboard viewer** — `browser/01-dashboard-viewer.png`.
   `Quarterly Revenue`: one visible `.chart-title` heading from
   `chartml-leptos 6`, zero `<svg>` titles. No duplicate HTML caption. The
   fixture includes separate `type: style` and `type: config` ChartML fences;
   the rendered chart resolved the document-scoped config to height 275.
2. **Chart builder preview** — `browser/02-chart-builder.png`.
   `Quarterly Revenue`: one visible `.chart-title` heading in
   `.chart-builder-preview`, zero `<svg>` titles; the preview resolved the same
   document-scoped named style/config to height 275.
3. **Chat chart** — `browser/03-chat-chart.png`.
   `Monthly Revenue` in the seeded `E2E Chart Info Test Session`
   (`ses_7420c9c96b034a18be83`): one visible `.chart-title`, zero `<svg>` titles.
4. **PDF export** — `browser/04-pdf-export.png` (rendered from the real
   `GET /api/v1/dashboards/{id}/export/pdf` response). ChartML 6 draws
   `Quarterly Revenue` inside the chart PNG; the host-generated figure caption
   was removed, so the page shows the title once and no caption below the image.
   The embedded chart PNG is 1464x614 (`pdfimages -list`), confirming the
   document-scoped config height (275 CSS px at 144 DPI plus padding) reached
   the server renderer instead of the default 400 px height.
5. **MCP chart app** — `browser/05-mcp-chart-app.png`.
   `MCP Revenue` rendered by the built `apps/mcp-chart-app-wasm` ChartML 6
   bundle inside its host page: one visible `.chart-title`, zero `<svg>` titles.
6. **Alert email chart image** — `browser/06-alert-email.png` (real alert email
   HTML from `process_message_for_email` + `build_watch_alert_email`, rendered
   in the browser with the rendered light/dark chart PNGs inlined).
   `Alert Revenue` is drawn once inside the chart PNG; the duplicate
   `<p class="attribution">{title}</p>` caption is gone (title remains in the
   image `alt` text only).

## Automated checks

Final CI-equivalent checks run locally at head
`553e06f759145950ecd8271cfe01aaf81c5ce54c` (rebased onto `5384e471`):

- `cargo metadata --locked` (root and MCP chart app) — pass; ChartML crates
  resolve to 6.0.0 (transitive `chartml-forecast` stays 5.0.1).
- `cargo test --locked -p kyomi-core --test schema_parity -- --nocapture` —
  63 passed, 0 failed.
- `KYOMI_REQUIRE_POSTGRES_TESTS=1 FRONTEND_URL=https://ci-test.kyomi.invalid cargo test --locked --workspace --lib --bins --tests --exclude kyomi-desktop --exclude kyomi-datasource-server` —
  5033 passed, 0 failed, 24 ignored.
- `cargo test --locked --workspace --doc --exclude kyomi-desktop --exclude kyomi-datasource-server` —
  2 passed, 0 failed, 16 ignored.
- `trunk build` in `crates/kyomi-ui` (with the documented local macOS WASM
  LLVM `PATH`/`CC_wasm32_unknown_unknown`/`AR_wasm32_unknown_unknown`
  environment), then `cargo test --locked -p kyomi-server --test contract_ssr -- --include-ignored` —
  11 passed, 0 failed.
- `scripts/preflight-clippy.sh` (un-narrowed: workspace excluding desktop,
  all targets incl. tests, `kyomi-ui` wasm32, MCP chart app) — CLEAN in all
  four passes.
- `cargo test --locked` in `apps/mcp-chart-app-wasm` — 23 passed, 0 failed.
- `cargo build --locked --profile dev-server -p kyomi-server` and
  `apps/mcp-chart-app-wasm/build.sh` — pass.
- Browser proof at head `553e06f7` — PASS (dashboard viewer + chart builder
  show title once, 0 SVG titles, document style/config height 275; chat title
  once; PDF endpoint PASS with embedded chart PNG 1464x614; MCP chart app PASS
  with title once). Stored-dashboard validation rerun; throwaway dashboard and
  Chart Builder Copilot session deleted.

## Evidence notes

- Shared `kyomi-chartml-document` crate separates and validates document-scoped
  `style`/`config` components; viewer, WYSIWYG, chart builder, PDF export,
  alert email, and Slack all use it to register those components on render
  instances. Component-only style/config fences produce no chart card or email
  placeholder; source/params components retain their prior behavior. The crate
  stays separate rather than folding into an existing shared crate:
  `kyomi-agent` is server-only, `kyomi-ui` is wasm32/hydrate-only, and
  `kyomi-chart-theme` is the palette/theme crate consumed by the independent
  MCP chart-app workspace (document parsing there would mix unrelated concerns
  and broaden that shared crate's dependency surface). `kyomi-chartml-document`
  is the small shared piece
  depending only on `chartml-core` + `serde_yaml` used by both browser and
  server paths, replacing duplicated splitting/extraction between
  `markdown_renderer.rs` and `chartml_utils.rs`.
- Browser proof used Playwright `chromium_headless_shell-1217` with
  `--use-mock-keychain --password-store=basic` against the local worktree dev
  server, logging in as the seeded e2e user. The throwaway dashboard fixture
  created for the dashboard/PDF proof was deleted after the run, and the
  throwaway Chart Builder Copilot session created when opening the chart
  builder was deleted; the stored dev dashboard row was not modified.
- The MCP chart app screenshot was produced by `apps/mcp-chart-app-wasm/build.sh`
  (ChartML 6.0.x) served from that worktree's `chart_app.html`, embedded in a
  local host page.
- The alert email screenshot used the real ChartML 6 PNG render for both light
  and dark surface variants and the real generated alert email HTML; the
  generated cid images were inlined only for browser display.
- The seeded E2E chat fixture rows were legacy plaintext and could not be
  decrypted by the current encrypted chat reader. For the browser proof they
  were re-encrypted through the real `update_message_content` server fn, the
  chat chart was captured, and the rows were restored to their exact original
  bytes afterwards (verified by `md5(content)`). No chat fixture change
  remains.
- ChartML 6 draws titles on PNG paths (`chartml-render` `render_to_png`), so the
  PDF `#figure` has no Typst caption and the alert email has no HTML caption;
  the HTML title heading on web surfaces comes from `chartml-leptos 6`, which
  passes `title_heading: true` to suppress the SVG title.
