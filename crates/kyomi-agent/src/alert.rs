// SPDX-License-Identifier: AGPL-3.0-or-later

//! Alert delivery — sends watch alerts/reports via WebSocket, email, and Web Push.
//!
//! This module orchestrates alert delivery across all configured channels.
//! Each channel is best-effort: failure in one channel does not affect others.
//!
//! Delivery channels:
//! 1. **WebSocket** — Always sent. Toast notification + badge update.
//! 2. **Email** — If `watch.alert_emails_enabled` and `watch.alert_emails` is set.
//! 3. **Web Push** — If VAPID is configured and user has push subscriptions.
//!
//! Slack delivery was moved to the `kyomi-slack` enterprise crate (Phase 12).
//! It is invoked via the `PlatformRegistry` when wired in (Task 5).

use std::sync::{Arc, LazyLock};

use crate::tools::QueryContext;
use kyomi_auth::email_service::{EmailSendError, EmailService};
use kyomi_auth::mcp_connection_oauth::McpAuthorizer;
use kyomi_types::truncate_preview;
use kyomi_core::platform::PlatformRegistry;
use kyomi_auth::websocket::helpers as ws_helpers;
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::models::Watch;
use kyomi_core::{Config, DbPool, WatchMode};
use tracing::{error, info, warn};

// ---------------------------------------------------------------------------
// Row types
// ---------------------------------------------------------------------------

#[derive(sqlx::FromRow)]
struct EmailRow {
    email: String,
}

// ---------------------------------------------------------------------------
// Orchestrator
// ---------------------------------------------------------------------------

/// Deliver a watch alert/report via all configured channels.
///
/// Channels (all best-effort):
/// 1. **WebSocket** — Always sent. Toast notification + badge update.
/// 2. **Messaging platforms** — Via `PlatformRegistry` and `watch_alert_channels` table.
/// 3. **Email** — If `watch.alert_emails_enabled` and `watch.alert_emails` set.
/// 4. **Web Push** — If VAPID is configured and user has push subscriptions.
///
/// Each channel is independent — failure in one does not affect the others.
/// Errors are logged but never propagated.
#[allow(clippy::too_many_arguments)]
pub async fn deliver_watch_alert(
    db: &DbPool,
    encryption_key: &Arc<[u8; 32]>,
    ws_manager: &WebSocketManager,
    config: &Arc<Config>,
    email_service: &EmailService,
    connect_registry: Option<kyomi_datasource_server::ConnectRegistry>,
    mcp: &McpAuthorizer,
    platforms: &Arc<PlatformRegistry>,
    watch: &Watch,
    execution_id: i32,
    alert_title: &str,
    summary: &str,
    message: &str,
    mode: WatchMode,
) {
    // 1. WebSocket: Always send the alert notification.
    // Use summary for clean plain-text preview; fall back to truncated markdown for
    // backward compat during rolling deploys where summary might be empty.
    let preview = if summary.is_empty() {
        truncate_preview(message, 120)
    } else {
        truncate_preview(summary, 120)
    };

    ws_helpers::send_watch_alert(
        ws_manager.for_workspace(&watch.workspace_id),
        &watch.created_by,
        &watch.watch_id,
        &watch.name,
        &execution_id.to_string(),
        &preview,
        summary,
    )
    .await;

    // Build a lightweight query context shared by email and platform paths.
    let query_ctx = QueryContext {
        db: db.clone(),
        user_id: watch.created_by.clone(),
        workspace_id: watch.workspace_id.clone(),
        encryption_key: encryption_key.clone(),
        config: config.clone(),
        connect_registry,
    };

    // 2. Platform alert delivery (Slack, Teams, etc.) via PlatformRegistry.
    match kyomi_core::platform::get_watch_alert_channels(db, &watch.watch_id).await {
        Ok(channels) => {
            for channel in channels {
                if let Some(platform) = platforms.get(&channel.channel_type) {
                    let payload = kyomi_core::platform::AlertPayload {
                        watch_name: watch.name.clone(),
                        alert_title: alert_title.to_string(),
                        markdown: message.to_string(),
                        charts: vec![],
                        execution_id,
                        web_url: format!(
                            "{}/inbox?alert={}",
                            config.frontend_url, execution_id
                        ),
                        mode,
                        creator_user_id: watch.created_by.clone(),
                        workspace_id: watch.workspace_id.clone(),
                    };
                    if let Err(e) = platform.send_alert(&channel.channel_id, &payload).await {
                        warn!(
                            platform = %channel.channel_type,
                            channel_id = %channel.channel_id,
                            error = %e,
                            "Platform alert delivery failed"
                        );
                    }
                }
            }
        }
        Err(e) => {
            warn!(
                watch_id = %watch.watch_id,
                error = %e,
                "Failed to load watch alert channels"
            );
        }
    }

    // 3. Email: If watch has email alerts enabled and recipients configured.
    if watch.alert_emails_enabled
        && let Some(ref emails_str) = watch.alert_emails
    {
        let email_list: Vec<&str> = emails_str
            .split(',')
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .collect();

        if !email_list.is_empty() {
            // Self-hosted servers send through their own SMTP server.
            if !config.can_send_email() {
                tracing::warn!(
                    watch_id = %watch.watch_id,
                    "Watch email alerts skipped: SMTP not configured"
                );
            } else {
            // Look up creator email for attribution
            let creator_email = lookup_creator_email(db, &watch.created_by).await;

            if email_service.is_configured() {
                let success = send_watch_alert_emails(
                        email_service,
                        &email_list,
                        &AlertEmailParams {
                            watch_name: &watch.name,
                            alert_title,
                            message,
                            execution_id,
                            frontend_url: &config.frontend_url,
                            creator_email: creator_email.as_deref(),
                            mode,
                        },
                        &query_ctx,
                        mcp,
                    )
                    .await;

                let log_type = if mode == WatchMode::Report { "report" } else { "alert" };
                if success {
                    info!(
                        watch_id = %watch.watch_id,
                        recipients = email_list.len(),
                        "Email {log_type} sent to {} recipient(s)",
                        email_list.len()
                    );
                } else {
                    warn!(
                        watch_id = %watch.watch_id,
                        "Some email notifications failed to send"
                    );
                }
            } else {
                warn!(
                    watch_id = %watch.watch_id,
                    "Email alerts configured but SMTP is not set up"
                );
            }
            }
        }
    }

    // 4. Web Push: Send to all subscribed devices for the watch creator.
    if let Some(vapid_config) = build_vapid_config(config) {
        let is_report = mode == WatchMode::Report;
        let push_payload = push_payload(watch, execution_id, summary, mode);

        // KYO-219: dedicated client with redirects disabled — see
        // `push_http_client` doc comment for why this must not be
        // `kyomi_datasource_server::http_client()`.
        let http_client = crate::web_push::push_http_client()
            .expect("building HTTP client with user_agent should not fail");
        let push_count = crate::web_push::send_push_notifications(
            db,
            &http_client,
            &vapid_config,
            &watch.created_by,
            &push_payload,
        )
        .await;

        if push_count > 0 {
            let log_type = if is_report { "report" } else { "alert" };
            info!(
                watch_id = %watch.watch_id,
                devices = push_count,
                "Sent push {log_type} to {push_count} device(s)"
            );
        }
    }

    let log_type = if mode == WatchMode::Report { "report" } else { "alert" };
    info!(
        watch_id = %watch.watch_id,
        execution_id = execution_id,
        alert_title = %alert_title,
        mode = %mode,
        "Delivered watch {log_type}"
    );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// What a push notification says. It can show on a locked screen, so it is the
/// watch's name and the short summary, and nothing else from the alert.
fn push_payload(
    watch: &Watch,
    execution_id: i32,
    summary: &str,
    mode: WatchMode,
) -> crate::web_push::PushPayload {
    crate::web_push::PushPayload {
        notification_type: if mode == WatchMode::Report {
            "watch_report".into()
        } else {
            "watch_alert".into()
        },
        execution_id,
        title: watch.name.clone(),
        body: truncate_preview(summary, 120),
        // The workspace lets the app switch to it before showing the alert.
        url: format!(
            "/inbox?alert={execution_id}&workspace={}",
            watch.workspace_id
        ),
    }
}

/// Build a VAPID config from the application config, if VAPID keys are configured.
///
/// Returns `None` if either `vapid_private_key` or `vapid_contact` is not set.
fn build_vapid_config(config: &Config) -> Option<crate::web_push::VapidConfig> {
    let private_key = config.vapid_private_key.as_ref()?;
    let contact = config.vapid_contact.as_ref()?;

    match crate::web_push::VapidConfig::from_config(private_key, contact) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            error!(error = %e, "Failed to parse VAPID config");
            None
        }
    }
}

/// Look up the creator's email address for email attribution.
async fn lookup_creator_email(db: &DbPool, user_id: &str) -> Option<String> {
    let row: Option<EmailRow> = kyomi_core::db_fetch_optional!(
        db, EmailRow,
        "SELECT email FROM users WHERE user_id = $1",
        user_id
    )
    .ok()?;
    row.map(|r| r.email)
}

// ---------------------------------------------------------------------------
// Email delivery
// ---------------------------------------------------------------------------

struct AlertEmailParams<'a> {
    watch_name: &'a str,
    alert_title: &'a str,
    message: &'a str,
    execution_id: i32,
    frontend_url: &'a str,
    creator_email: Option<&'a str>,
    mode: WatchMode,
}

/// Send watch alert/report emails to all recipients.
///
/// Renders ChartML blocks to inline images (via chartml-rs) and attaches
/// the Kyomi logo as a CID image. Returns `true` if at least one email was
/// sent successfully.
async fn send_watch_alert_emails(
    email_service: &EmailService,
    emails: &[&str],
    params: &AlertEmailParams<'_>,
    query_ctx: &QueryContext,
    mcp: &McpAuthorizer,
) -> bool {
    if emails.is_empty() {
        return false;
    }

    // Process the message once (render charts, convert markdown → HTML).
    let (message_html, chart_images) =
        process_message_for_email(params.message, query_ctx, mcp).await;

    let mut any_success = false;

    for &email in emails {
        let (subject, html_body) = build_watch_alert_email(
            email,
            params.watch_name,
            params.alert_title,
            &message_html,
            params.execution_id,
            params.frontend_url,
            params.creator_email,
            params.mode,
        );

        match email_service
            .send_email(email, &subject, &html_body, None, None, &chart_images)
            .await
        {
            Ok(()) => any_success = true,
            // Per-recipient, because one bad address among several must not
            // read as "the alert was not delivered". Reported here because
            // `send_email` returns its reason rather than logging it
            // (KYO-697), and this loop previously discarded the outcome.
            Err(e) => tracing::error!(
                recipient = %email,
                watch_name = %params.watch_name,
                execution_id = %params.execution_id,
                error = %e,
                "Failed to send watch alert email"
            ),
        }
    }

    any_success
}

// ---------------------------------------------------------------------------
// Email message processing — ChartML → rendered CID images
// ---------------------------------------------------------------------------

/// Maximum number of charts to render for a single email.
const MAX_EMAIL_CHARTS: usize = 3;

/// Email chart render dimensions (CSS px). The `<img>` displays at this
/// size; the bitmap is rendered at [`EMAIL_CHART_DENSITY`] for sharpness.
const EMAIL_CHART_WIDTH: u32 = 600;
const EMAIL_CHART_HEIGHT: u32 = 350;

/// Render density in DPI. 144 = 2x the 72 DPI CSS-pixel baseline, so the
/// PNG has double the pixels of its display size and stays crisp on
/// high-DPI (retina) screens.
const EMAIL_CHART_DENSITY: u32 = 144;

/// Chart canvas fill for each color scheme. These MUST match the email
/// template's `.content-card` background colors (light default and the
/// `@media (prefers-color-scheme: dark)` override in
/// [`build_watch_alert_email`]) — the chart PNG sits on that card and the
/// canvas should disappear into it.
const EMAIL_CARD_LIGHT_RGB: [u8; 3] = [0xFF, 0xFF, 0xFF]; // .content-card #ffffff
const EMAIL_CARD_DARK_RGB: [u8; 3] = [0x24, 0x20, 0x1E]; // .content-card dark #24201E

/// Regex to capture the *content* inside ` ```chartml ... ``` ` fenced blocks.
static RE_CHARTML_CAPTURE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?s)```chartml\s*\n([\s\S]*?)\n```").expect("valid regex")
});

/// The YAML to draw for each chart of a list. A chart whose `data` names a
/// source keeps the list's sources with it; any other stands alone.
fn list_chart_yamls(items: &[String]) -> Vec<String> {
    let parsed: Vec<(&String, serde_json::Value)> = items
        .iter()
        .filter_map(|yaml| Some((yaml, serde_yaml::from_str(yaml).ok()?)))
        .collect();
    let sources: Vec<&serde_json::Value> = parsed
        .iter()
        .filter(|(_, item)| item["type"] == "source")
        .map(|(_, item)| item)
        .collect();
    parsed
        .iter()
        .filter(|(_, item)| item["type"] == "chart")
        .map(|(yaml, chart)| {
            if chart["data"].is_string() && !sources.is_empty() {
                // JSON is YAML, and writing it cannot fail.
                let list = sources.iter().copied().chain([chart]).cloned();
                serde_json::Value::Array(list.collect()).to_string()
            } else {
                (*yaml).clone()
            }
        })
        .collect()
}

/// Process a watch message for email delivery.
///
/// 1. Extract ChartML blocks and document-scoped style/config components from the message.
/// 2. **Resolve data queries** — execute SQL against datasources to populate inline rows.
/// 3. Render up to [`MAX_EMAIL_CHARTS`] charts via the chart-renderer service; a block
///    holding a list counts each of its charts.
/// 4. Render metric HTML or `<img src="cid:...">` chart fragments.
/// 5. Remove component-only ChartML fences; replace remaining (unrendered)
///    ChartML/YAML-chart blocks with placeholder text.
/// 6. Escape and convert message segments, then insert generated chart HTML.
///
/// Returns `(html_content, cid_images)`.
async fn process_message_for_email(
    message: &str,
    query_ctx: &QueryContext,
    mcp: &McpAuthorizer,
) -> (String, Vec<(String, Vec<u8>)>) {
    use crate::chartml_factory;
    use crate::tools::chart_data_resolver::{self, ChartDataError};
    use crate::tools::chart_palettes;
    use kyomi_chartml_document::split_chartml_render_block;

    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    let mut rendered_blocks = Vec::new();

    // Collect all chartml blocks with their byte ranges and YAML content.
    let raw_blocks: Vec<(std::ops::Range<usize>, String)> = RE_CHARTML_CAPTURE
        .captures_iter(message)
        .filter_map(|cap| {
            let full_match = cap.get(0)?;
            let yaml_content = cap[1].to_string();
            Some((full_match.start()..full_match.end(), yaml_content))
        })
        .collect();

    // Collect document-scoped style/config components and separate valid
    // component-only fences from renderable chart blocks. Component-only
    // fences are removed without an email placeholder and do not consume the
    // chart limit; other components and malformed items stay on main's path.
    let mut components: Vec<String> = Vec::new();
    let mut blocks: Vec<std::ops::Range<usize>> = Vec::new();
    // Each chart to draw, with the index of its block.
    let mut charts: Vec<(usize, String)> = Vec::new();
    for (range, yaml_content) in raw_blocks {
        let parts = split_chartml_render_block(&yaml_content);
        let component_only = parts.yamls.is_empty() && !parts.components.is_empty();
        components.extend(parts.components);
        if component_only {
            // This fence contained only valid document-scoped style/config
            // components, so render nothing for it.
            rendered_blocks.push((range, String::new()));
        } else {
            // A list is a chart per item, as in the PDF and Slack.
            let mut yamls = parts.yamls;
            if yamls.len() > 1 {
                yamls = list_chart_yamls(&yamls);
            }
            charts.extend(yamls.into_iter().map(|yaml| (blocks.len(), yaml)));
            blocks.push(range);
        }
    }

    // What stands in each chart's place, last chart first.
    let mut drawn: Vec<(usize, String)> = Vec::new();

    if !charts.is_empty() {
        // Get user's palette preference for chart rendering. The email path
        // renders both a light and a dark variant, so we materialize both
        // color lists from a single DB lookup here.
        let (light_palette, dark_palette) =
            chart_palettes::get_user_palette_light_dark(&query_ctx.db, &query_ctx.user_id).await;

        // Keep the existing reverse rendering order; ranges refer to the original message.
        for (idx, (block, yaml_content)) in charts.iter().enumerate().rev() {
            if idx >= MAX_EMAIL_CHARTS {
                // Replace with placeholder
                drawn.push((
                    *block,
                    "[Chart available - view in Kyomi]".to_string(),
                ));
                continue;
            }

            // Parse YAML → serde_json::Value to resolve data.
            let spec: serde_json::Value = match serde_yaml::from_str::<serde_json::Value>(yaml_content) {
                Ok(v) => v,
                Err(e) => {
                    warn!(error = %e, "Failed to parse ChartML YAML for email rendering");
                    drawn.push((
                        *block,
                        "[Chart available - view in Kyomi]".to_string(),
                    ));
                    continue;
                }
            };

            // Resolve data queries → inline rows (execute SQL against datasources).
            let resolved_spec = match chart_data_resolver::resolve_chart_data(&spec, query_ctx, mcp).await {
                Ok(s) => s,
                Err(ChartDataError::Mcp { message, .. }) => {
                    warn!(error = %message, chart_idx = idx, "Failed to resolve MCP chart data for email");
                    let title = crate::chartml_utils::get_chart_title(&spec);
                    drawn.push((*block, unavailable_chart_email_html(&title, &message)));
                    continue;
                }
                Err(e) => {
                    warn!(error = %e, chart_idx = idx, "Failed to resolve chart data for email — using placeholder");
                    drawn.push((
                        *block,
                        "[Chart available - view in Kyomi]".to_string(),
                    ));
                    continue;
                }
            };

            // Metric types: render as native HTML (table-based layout)
            // instead of PNG rasterization — MetricRenderer outputs CSS Grid
            // which doesn't survive resvg.  Mirrors Slack and PDF dispatch.
            let viz_type = crate::chartml_utils::get_visualize_type(&resolved_spec);
            if let Some("metric") = viz_type.as_deref() {
                let metric_html = match chart_data_resolver::with_final_rows(
                    resolved_spec,
                    &components,
                )
                .await
                {
                    Ok(spec) => render_metric_email_html(&spec),
                    Err(e) => {
                        warn!(error = %e, chart_idx = idx, "Failed to calculate chart data for email — using placeholder");
                        "[Chart available - view in Kyomi]".to_string()
                    }
                };
                drawn.push((*block, metric_html));
                continue;
            }

            // Extract a title for the alt text.
            let chart_title = resolved_spec
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Chart");

            // Convert resolved spec to YAML for chartml-rs
            let resolved_yaml = match serde_yaml::to_string(&resolved_spec) {
                Ok(y) => y,
                Err(e) => {
                    warn!(error = %e, chart_idx = idx, "Failed to serialize spec to YAML");
                    drawn.push((
                        *block,
                        "[Chart available - view in Kyomi]".to_string(),
                    ));
                    continue;
                }
            };

            // Render the chart to PNG via chartml-rs (Rust-native, no HTTP).
            // Two variants: light (shown by default) and dark (swapped in by
            // the template's prefers-color-scheme media query). Each canvas
            // matches the content-card surface it sits on.
            match chartml_factory::render_chart_to_png_on_surface(
                &resolved_yaml,
                EMAIL_CHART_WIDTH,
                EMAIL_CHART_HEIGHT,
                EMAIL_CHART_DENSITY,
                Some(&light_palette),
                chartml_factory::RenderSurface {
                    dark: false,
                    background: EMAIL_CARD_LIGHT_RGB,
                },
                &components,
            ).await {
                Ok(light_png) => {
                    // Safe: uuid::Uuid::new_v4().to_string() is always ASCII
                    // hex + hyphens, so byte index 8 is always a char
                    // boundary. See KYO-211.
                    let uid = &uuid::Uuid::new_v4().to_string()[..8];
                    let cid_light = format!("chart_{idx}_light_{uid}");

                    // The dark variant is an enhancement — if it fails, the
                    // email still goes out with the light chart only.
                    let cid_dark = match chartml_factory::render_chart_to_png_on_surface(
                        &resolved_yaml,
                        EMAIL_CHART_WIDTH,
                        EMAIL_CHART_HEIGHT,
                        EMAIL_CHART_DENSITY,
                        Some(&dark_palette),
                        chartml_factory::RenderSurface {
                            dark: true,
                            background: EMAIL_CARD_DARK_RGB,
                        },
                        &components,
                    ).await {
                        Ok(dark_png) => {
                            let cid = format!("chart_{idx}_dark_{uid}");
                            images.push((cid.clone(), dark_png));
                            Some(cid)
                        }
                        Err(e) => {
                            warn!(error = %e, chart_idx = idx, "Failed to render dark chart variant for email — sending light only");
                            None
                        }
                    };

                    let img_html =
                        build_chart_img_html(&cid_light, cid_dark.as_deref(), chart_title);
                    drawn.push((*block, img_html));
                    images.push((cid_light, light_png));
                }
                Err(e) => {
                    warn!(error = %e, chart_idx = idx, "Failed to render chart for email");
                    drawn.push((
                        *block,
                        "[Chart available - view in Kyomi]".to_string(),
                    ));
                }
            }
        }
    }

    for (block, range) in blocks.into_iter().enumerate() {
        let parts: Vec<&str> = drawn
            .iter()
            .rev()
            .filter(|(of, _)| *of == block)
            .map(|(_, html)| html.as_str())
            .collect();
        rendered_blocks.push((range, parts.join("<br>")));
    }

    let html = email_html_with_charts(message, rendered_blocks);

    (html, images)
}

/// The box in a chart's place when its MCP source failed: the chart's title
/// and why it could not be drawn. Both can carry another server's text.
fn unavailable_chart_email_html(title: &str, message: &str) -> String {
    let title = escape_html(title);
    let message = escape_html(message);
    format!(
        r#"<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="margin: 16px 0;"><tr><td style="background-color: #FAFAF8; border: 1px solid #E8E5DE; border-radius: 8px; padding: 20px; text-align: center; word-break: break-word;"><p style="font-size: 13px; color: #6B6660; margin: 0 0 4px 0;">{title}</p><p style="font-size: 14px; color: #1C1917; margin: 0;">{message}</p></td></tr></table>"#
    )
}

/// Convert untrusted message segments before inserting generated chart HTML.
/// Byte ranges refer to the original message, so chart fragments cannot be
/// forged by text markers or reinterpreted as Markdown.
fn email_html_with_charts(message: &str, mut charts: Vec<(std::ops::Range<usize>, String)>) -> String {
    charts.sort_by_key(|(range, _)| range.start);
    let mut html = String::new();
    let mut cursor = 0;
    for (range, chart) in charts {
        html.push_str(&markdown_to_simple_html(&message[cursor..range.start]));
        html.push_str(&chart);
        cursor = range.end;
    }
    html.push_str(&markdown_to_simple_html(&message[cursor..]));
    html
}

/// Build the inline HTML for a rendered email chart.
///
/// Emits a light `<img>` (shown by default) and, when a dark render is
/// available, a hidden dark `<img>` that the template's
/// `@media (prefers-color-scheme: dark)` block swaps in (`.chart-light` /
/// `.chart-dark` rules in [`build_watch_alert_email`]). Clients without
/// media-query support only ever show the light chart — matching the rest
/// of the email, which also stays light there.
///
/// The dark variant is wrapped in `<!--[if !mso]><!-- -->` so classic
/// Outlook (Word engine), which ignores `display: none` on images, never
/// parses it. `mso-hide: all` plus `max-height: 0; overflow: hidden` cover
/// the remaining clients that ignore `display: none` alone.
///
/// `title` is only the image's alt text: ChartML 6 draws the chart's `title`
/// inside the PNG (`render_to_png`, CHA-59), so a visible caption here would
/// show it twice.
///
/// This generated block is inserted after untrusted Markdown conversion.
///
/// `width="600"` pins the display size: the PNG is rendered at 2x density
/// ([`EMAIL_CHART_DENSITY`]) and downsampling keeps it crisp on high-DPI
/// screens.
fn build_chart_img_html(cid_light: &str, cid_dark: Option<&str>, title: &str) -> String {
    let title = escape_html(title);
    let w = EMAIL_CHART_WIDTH;
    let img_style =
        format!("width: 100%; max-width: {w}px; height: auto; border-radius: 8px;");

    let light_img = format!(
        r#"<div class="chart-light"><img src="cid:{cid_light}" alt="{title}" width="{w}" style="{img_style} box-shadow: 0 2px 8px rgba(0,0,0,0.1);"></div>"#
    );

    let dark_img = match cid_dark {
        Some(cid) => format!(
            r#"<!--[if !mso]><!--><div class="chart-dark" style="display: none; max-height: 0; overflow: hidden; mso-hide: all;"><img src="cid:{cid}" alt="{title}" width="{w}" style="{img_style}"></div><!--<![endif]-->"#
        ),
        None => String::new(),
    };

    format!(
        r#"<table role="presentation" align="center" width="100%" cellpadding="0" cellspacing="0" border="0" style="margin: 20px 0;"><tr><td align="center">{light_img}{dark_img}</td></tr></table>"#
    )
}

/// Minimal HTML escape for text interpolated into the email body and
/// attribute values (chart titles come from user-authored ChartML specs).
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Render a metric ChartML spec as email-compatible HTML.
///
/// Uses table-based layout (email clients don't support CSS Grid) with inline
/// styles only. Inserted after untrusted Markdown conversion.
///
/// Mirrors the data-extraction pattern from `render_metric_slack_blocks` (Slack)
/// and `render_metric_typst_markup` (PDF).
fn render_metric_email_html(spec: &serde_json::Value) -> String {
    use crate::chartml_utils;
    use crate::d3_format;
    use serde_json::json;

    let visualize = spec.get("visualize").cloned().unwrap_or(json!({}));
    let data = spec.get("data").cloned().unwrap_or(json!({}));
    let rows = data
        .get("rows")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();

    let title = chartml_utils::get_chart_title(spec);
    let label = visualize
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or(&title);

    if rows.is_empty() {
        let label_esc = escape_html(label);
        return format!(
            r#"<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="margin: 16px 0;"><tr><td style="background-color: #FAFAF8; border: 1px solid #E8E5DE; border-radius: 8px; padding: 20px; text-align: center;"><p style="font-size: 13px; color: #6B6660; margin: 0 0 4px 0;">{label_esc}</p><p style="font-size: 24px; font-weight: 700; color: #1C1917; margin: 0;">No data</p></td></tr></table>"#
        );
    }

    let first_row = &rows[0];
    let value_field = visualize
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let format_str = visualize
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let raw_value = first_row.get(value_field).cloned().unwrap_or(json!(null));

    let formatted = d3_format::metric_value_text(&raw_value, format_str);

    // Trend calculation — mirrors pdf_export.rs:434-458
    let trend_html = if let Some(compare_field) =
        visualize.get("compareWith").and_then(|v| v.as_str())
    {
        // A missing value or a word has no change to report.
        let current = raw_value.as_f64();
        let previous = first_row.get(compare_field).and_then(|v| v.as_f64());

        if let (Some(current), Some(previous)) = (current, previous)
            && previous != 0.0
        {
            let pct_change = ((current - previous) / previous.abs()) * 100.0;
            let invert = visualize
                .get("invertTrend")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_positive = if invert {
                pct_change <= 0.0
            } else {
                pct_change >= 0.0
            };
            let arrow = if pct_change > 0.0 {
                "&#9650;"
            } else if pct_change < 0.0 {
                "&#9660;"
            } else {
                "&#8212;"
            };
            let color = if is_positive { "#059669" } else { "#DC2626" };
            format!(
                r#"<p style="font-size: 13px; color: {color}; margin: 4px 0 0 0;">{arrow} {:.1}% vs previous</p>"#,
                pct_change.abs()
            )
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let label_esc = escape_html(label);
    let value_esc = escape_html(&formatted);

    format!(
        r#"<table role="presentation" cellpadding="0" cellspacing="0" border="0" width="100%" style="margin: 16px 0;"><tr><td style="background-color: #FAFAF8; border: 1px solid #E8E5DE; border-radius: 8px; padding: 20px; text-align: center;"><p style="font-size: 13px; color: #6B6660; margin: 0 0 4px 0;">{label_esc}</p><p style="font-size: 28px; font-weight: 700; color: #1C1917; margin: 0;">{value_esc}</p>{trend_html}</td></tr></table>"#
    )
}

// ---------------------------------------------------------------------------
// Email template building
// ---------------------------------------------------------------------------

/// Build a watch alert/report email.
///
/// The `message_html` parameter should already be processed (ChartML rendered
/// or stripped, markdown converted to HTML) via [`process_message_for_email`].
///
/// Returns `(subject, html_body)`.
/// Ports the Python `build_watch_alert` template from `email_templates/templates.py`.
#[allow(clippy::too_many_arguments)]
fn build_watch_alert_email(
    recipient_email: &str,
    watch_name: &str,
    alert_title: &str,
    message_html: &str,
    execution_id: i32,
    frontend_url: &str,
    configured_by_email: Option<&str>,
    mode: WatchMode,
) -> (String, String) {
    let is_report = mode == WatchMode::Report;
    let type_label = if is_report { "Report" } else { "Alert" };
    let type_label_lower = if is_report { "report" } else { "alert" };

    // Subject line
    let subject_text = if alert_title.is_empty() {
        format!("{type_label}: {watch_name}")
    } else {
        alert_title.to_string()
    };
    let emoji = if is_report { "📊" } else { "🔔" };
    let subject = format!("{emoji} {subject_text}");

    let view_url = escape_html(&format!("{frontend_url}/inbox?alert={execution_id}"));
    let watch_name = escape_html(watch_name);
    let alert_title = escape_html(alert_title);


    // Attribution text (matches Python build_watch_alert_with_content wording)
    let (attribution_html, footer_reason) = match configured_by_email {
        Some(configured_by) if configured_by.to_lowercase() != recipient_email.to_lowercase() => {
            let configured_by = escape_html(configured_by);
            (
                format!(
                    "{configured_by} configured this {type_label_lower} to be sent to you."
                ),
                format!(
                    "{configured_by} added you to the \"{watch_name}\" watch {type_label_lower}s"
                ),
            )
        }
        _ => (
            format!(
                "You configured email {type_label_lower}s for \"{watch_name}\"."
            ),
            format!(
                "you enabled email {type_label_lower}s for \"{watch_name}\""
            ),
        ),
    };

    // Accent color: green for reports, amber for alerts
    let accent_color = if is_report { "#059669" } else { "#d97706" };

    // Badge background: light green for reports, warm amber for alerts
    let badge_bg = if is_report { "#ecfdf5" } else { "#fef3c7" };

    // Title text (no emoji — emoji goes in the badge only)
    let title_text = if alert_title.is_empty() {
        format!("Watch {type_label}")
    } else {
        alert_title
    };

    // Build HTML email — matches Python build_watch_alert_with_content + build_html_email wrapper
    let html_body = format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <meta name="color-scheme" content="light dark">
    <meta name="supported-color-schemes" content="light dark">
    <style>
        :root {{ color-scheme: light dark; }}
        body {{
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;
            line-height: 1.6;
            color: #1C1917;
            max-width: 600px;
            margin: 0 auto;
            padding: 20px;
            background-color: #FAFAF8;
        }}
        .header {{
            text-align: center;
            margin-bottom: 16px;
            padding: 16px 0;
            border-bottom: 1px solid #E8E5DE;
        }}
        .logo-img {{
            height: 48px;
            width: auto;
        }}
        .content {{
            padding: 20px 0;
        }}
        h1 {{
            color: #1C1917;
            font-size: 24px;
            font-weight: 700;
            margin-bottom: 16px;
        }}
        h2 {{
            color: #1C1917;
            font-size: 20px;
            font-weight: 600;
            margin: 24px 0 12px 0;
        }}
        h3 {{
            color: #1C1917;
            font-size: 18px;
            font-weight: 600;
            margin: 20px 0 10px 0;
        }}
        p {{
            color: #6B6660;
            font-size: 14px;
            margin: 12px 0;
        }}
        .highlight {{
            background-color: #fffbeb;
            border-left: 4px solid #d97706;
            padding: 16px;
            margin: 24px 0;
            border-radius: 0 8px 8px 0;
        }}
        .cta {{
            text-align: center;
            margin: 32px 0;
        }}
        .button {{
            display: inline-block;
            background-color: #d97706;
            color: #ffffff !important;
            padding: 14px 28px;
            text-decoration: none;
            border-radius: 8px;
            font-weight: 600;
            font-size: 14px;
        }}
        .footer {{
            margin-top: 20px;
            padding-top: 16px;
            border-top: 1px solid #E8E5DE;
            text-align: center;
            color: #9C9790;
            font-size: 12px;
        }}
        .footer a {{
            color: #6B6660;
            text-decoration: none;
        }}
        .footer a:hover {{
            text-decoration: underline;
        }}
        .attribution {{ color: #9C9790; }}
        .content-card {{ background: #ffffff; }}
        @media (prefers-color-scheme: dark) {{
            body {{ background-color: #12100F !important; color: #F5F3EF !important; }}
            h1, h2, h3, h4 {{ color: #F5F3EF !important; }}
            p {{ color: #A8A29E !important; }}
            strong {{ color: #F5F3EF !important; }}
            .content-card {{ background: #24201E !important; }}
            .header {{ border-bottom-color: #2E2925 !important; }}
            .footer {{ border-top-color: #2E2925 !important; color: #78716C !important; }}
            .footer a {{ color: #A8A29E !important; }}
            th {{ color: #F5F3EF !important; background-color: #24201E !important; }}
            td {{ background-color: #1A1715 !important; color: #A8A29E !important; }}
            tr {{ border-color: #2E2925 !important; }}
            thead tr {{ background-color: #24201E !important; }}
            tbody tr {{ background-color: #1A1715 !important; }}
            .attribution {{ color: #78716C !important; }}
            .badge {{ background: #2E2925 !important; color: #F5F3EF !important; }}
            /* Swap chart variants: images can't restyle themselves, so a
               dark-canvas render replaces the light one. Built in
               build_chart_img_html; canvas colors in EMAIL_CARD_*_RGB. */
            .chart-light {{ display: none !important; }}
            .chart-dark {{ display: block !important; max-height: none !important; overflow: visible !important; }}
        }}
    </style>
</head>
<body style="background-color: #FAFAF8;">
    <div class="header">
        <a href="https://kyomi.ai" style="text-decoration: none;">
            <img src="cid:kyomi_logo" alt="Kyomi" class="logo-img" style="height: 48px; width: auto;">
        </a>
    </div>

    <div class="content">
        <!-- Header with badge -->
        <div style="margin-bottom: 24px;">
            <span class="badge" style="display: inline-block; background: {badge_bg}; color: {accent_color}; padding: 4px 12px; border-radius: 16px; font-size: 12px; font-weight: 600; text-transform: uppercase; letter-spacing: 0.5px;">
                {emoji} {type_label}
            </span>
        </div>

        <!-- Title -->
        <h1 style="font-size: 24px; font-weight: 700; margin: 0 0 8px 0; line-height: 1.3;">
            {title_text}
        </h1>

        <!-- Watch name -->
        <p style="font-size: 14px; margin: 0 0 24px 0;">
            From: <strong>{watch_name}</strong>
        </p>

        <!-- Content card -->
        <div class="content-card" style="border: 1px solid #E8E5DE; border-radius: 12px; padding: 24px; margin: 0 0 24px 0;">
            {message_html}
        </div>

        <!-- CTA Button -->
        <div style="text-align: center; margin: 32px 0;">
            <a href="{view_url}" style="display: inline-block; background: {accent_color}; color: #ffffff; padding: 14px 32px; text-decoration: none; border-radius: 8px; font-weight: 600; font-size: 15px;">
                View Full {type_label} in Kyomi
            </a>
        </div>

        <!-- Attribution -->
        <p class="attribution" style="font-size: 13px; text-align: center; margin: 24px 0 0 0;">
            {attribution_html}
        </p>
    </div>

    <div class="footer">
        <p style="margin: 0 0 8px 0;">You're receiving this because {footer_reason}.</p>
        <p style="margin: 0;">
            <a href="https://kyomi.ai/privacy">Privacy</a> &middot;
            <a href="https://kyomi.ai/terms">Terms</a> &middot;
            <a href="https://kyomi.ai" style="color: #d97706;">kyomi.ai</a>
        </p>
    </div>
</body>
</html>"#
    );

    (subject, html_body)
}

// ---------------------------------------------------------------------------
// Failure email (KYO-1083)
// ---------------------------------------------------------------------------

struct FailureEmailParams<'a> {
    watch_name: &'a str,
    watch_id: &'a str,
    workspace_id: &'a str,
    timezone: Option<&'a str>,
    mode: WatchMode,
    reason: &'a str,
    execution_id: i32,
    started_at: chrono::DateTime<chrono::Utc>,
    frontend_url: &'a str,
}

/// Send the creator the one failure email for this failing streak.
pub async fn send_watch_failure_email(
    email_service: &EmailService,
    watch: &Watch,
    execution_id: i32,
    started_at: chrono::DateTime<chrono::Utc>,
    reason: &str,
    recipient: &str,
    frontend_url: &str,
) -> Result<(), EmailSendError> {
    let (subject, html_body) = build_watch_failure_email(&FailureEmailParams {
        watch_name: &watch.name,
        watch_id: &watch.watch_id,
        workspace_id: &watch.workspace_id,
        timezone: watch.timezone.as_deref(),
        mode: watch.mode,
        reason,
        execution_id,
        started_at,
        frontend_url,
    });
    email_service
        .send_email(recipient, &subject, &html_body, None, None, &[])
        .await
}

/// Build the failure email for a watch whose second try also failed.
///
/// The intro says the same true thing whether the second try was the retry
/// five minutes later or the watch's own next scheduled run.
fn build_watch_failure_email(params: &FailureEmailParams<'_>) -> (String, String) {
    let watch_name = escape_html(params.watch_name);
    let reason = escape_html(params.reason);
    let when = escape_html(&kyomi_auth::watch_service::format_execution_time(
        params.started_at,
        params.timezone,
    ));
    let subject = format!("⚠️ Watch failed: {}", params.watch_name);
    let intro = match params.mode {
        WatchMode::Report => format!(
            "Your watch \"{watch_name}\" failed twice in a row, so there is no report for this run."
        ),
        WatchMode::Alert => format!(
            "Your watch \"{watch_name}\" failed twice in a row, so it could not check for you."
        ),
    };
    let query_value = |value: &str| -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    };
    let view_url = escape_html(&format!(
        "{}/watches?watch={}&run={}&workspace={}",
        params.frontend_url,
        query_value(params.watch_id),
        params.execution_id,
        query_value(params.workspace_id),
    ));

    let html_body = format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <meta name="color-scheme" content="light dark">
    <meta name="supported-color-schemes" content="light dark">
    <style>
        :root {{ color-scheme: light dark; }}
        body {{
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, sans-serif;
            line-height: 1.6;
            color: #1C1917;
            max-width: 600px;
            margin: 0 auto;
            padding: 20px;
            background-color: #FAFAF8;
        }}
        .header {{
            text-align: center;
            margin-bottom: 16px;
            padding: 16px 0;
            border-bottom: 1px solid #E8E5DE;
        }}
        .logo-img {{
            height: 48px;
            width: auto;
        }}
        .content {{ padding: 20px 0; }}
        h1 {{
            color: #1C1917;
            font-size: 24px;
            font-weight: 700;
            margin: 0 0 16px 0;
            line-height: 1.3;
        }}
        p {{
            color: #6B6660;
            font-size: 14px;
            margin: 12px 0;
        }}
        .details {{
            background-color: #ffffff;
            border: 1px solid #E8E5DE;
            border-radius: 12px;
            padding: 24px;
            margin: 0 0 24px 0;
        }}
        .details p {{ margin: 8px 0; }}
        .label {{ color: #1C1917; font-weight: 600; }}
        .cta {{ text-align: center; margin: 32px 0; }}
        .button {{
            display: inline-block;
            background-color: #d97706;
            color: #ffffff !important;
            padding: 14px 32px;
            text-decoration: none;
            border-radius: 8px;
            font-weight: 600;
            font-size: 15px;
        }}
        .attribution {{ font-size: 13px; text-align: center; margin: 24px 0 0 0; }}
        .footer {{
            margin-top: 20px;
            padding-top: 16px;
            border-top: 1px solid #E8E5DE;
            text-align: center;
            color: #9C9790;
            font-size: 12px;
        }}
        .footer p {{ color: #9C9790; font-size: 12px; }}
        .footer a {{ color: #6B6660; text-decoration: none; }}
        .footer a:hover {{ text-decoration: underline; }}
        @media (prefers-color-scheme: dark) {{
            body {{ background-color: #12100F !important; color: #F5F3EF !important; }}
            h1 {{ color: #F5F3EF !important; }}
            p {{ color: #A8A29E !important; }}
            .label {{ color: #F5F3EF !important; }}
            .details {{ background-color: #24201E !important; }}
            .header {{ border-bottom-color: #2E2925 !important; }}
            .footer {{ border-top-color: #2E2925 !important; color: #78716C !important; }}
            .footer p {{ color: #78716C !important; }}
            .footer a {{ color: #A8A29E !important; }}
            .attribution {{ color: #78716C !important; }}
        }}
    </style>
</head>
<body style="background-color: #FAFAF8;">
    <div class="header">
        <a href="https://kyomi.ai" style="text-decoration: none;">
            <img src="cid:kyomi_logo" alt="Kyomi" class="logo-img" style="height: 48px; width: auto;">
        </a>
    </div>

    <div class="content">
        <h1>Watch failed</h1>
        <p>{intro}</p>

        <div class="details" style="background-color: #ffffff;">
            <p><span class="label">Watch:</span> {watch_name}</p>
            <p><span class="label">When it ran:</span> {when}</p>
            <p><span class="label">Reason:</span> {reason}</p>
        </div>

        <div class="cta">
            <a href="{view_url}" class="button" style="background-color: #d97706;">View Run in Kyomi</a>
        </div>

        <p class="attribution">You received this because you created "{watch_name}".</p>
    </div>

    <div class="footer">
        <p style="margin: 0 0 8px 0;">You're receiving this because you created "{watch_name}" on Kyomi.</p>
        <p style="margin: 0;">
            <a href="https://kyomi.ai/privacy">Privacy</a> &middot;
            <a href="https://kyomi.ai/terms">Terms</a> &middot;
            <a href="https://kyomi.ai">kyomi.ai</a>
        </p>
    </div>
</body>
</html>"#
    );

    (subject, html_body)
}

// Cached regexes for email content processing.
static RE_YAML_CHART: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?s)```yaml\n.*?visualize:.*?```").expect("valid regex"));
static RE_BOLD: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\*\*(.+?)\*\*").expect("valid regex"));
static RE_ITALIC: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\*([^*]+)\*").expect("valid regex"));
static RE_H3: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^### (.+)$").expect("valid regex"));
static RE_H2: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^## (.+)$").expect("valid regex"));
static RE_H1: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^# (.+)$").expect("valid regex"));
static RE_LIST: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)(^- .+$(\n^- .+$)*)").expect("valid regex"));
static RE_NUMBERED_LIST: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)(^\d+\. .+$(\n^\d+\. .+$)*)").expect("valid regex"));
static RE_INLINE_CODE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"`([^`]+)`").expect("valid regex"));
static RE_LINK: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\[(.+?)\]\((.+?)\)").expect("valid regex"));
static RE_HR: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^---+$").expect("valid regex"));
/// Matches a markdown table: header row, separator row, and one or more data rows.
/// Allows optional trailing whitespace after `|` on each line (LLMs sometimes add it).
static RE_TABLE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?m)(\|[^\n]+\|[ \t]*\n\|[-:| \t]+\|[ \t]*\n(?:\|[^\n]+\|[ \t]*\n?)+)")
        .expect("valid regex")
});

/// Convert a single markdown table to an HTML table with inline styles for email.
fn markdown_table_to_html(table_text: &str) -> String {
    let lines: Vec<&str> = table_text
        .trim()
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();

    if lines.len() < 2 {
        return table_text.to_string();
    }

    let header_line = lines[0];
    if !header_line.starts_with('|') {
        return table_text.to_string();
    }

    // Parse header cells: split by |, skip first and last empty segments
    let headers: Vec<&str> = header_line
        .split('|')
        .skip(1)
        .collect::<Vec<_>>()
        .split_last()
        .map(|(_, rest)| rest.iter().map(|c| c.trim()).collect())
        .unwrap_or_default();

    if headers.is_empty() {
        return table_text.to_string();
    }

    // Skip separator line (line 1), parse data rows (line 2+)
    let rows: Vec<Vec<&str>> = lines[2..]
        .iter()
        .filter(|line| line.starts_with('|'))
        .map(|line| {
            let cells: Vec<&str> = line.split('|').skip(1).collect::<Vec<_>>();
            // Drop last empty segment from trailing |
            if cells.last().map(|c| c.trim().is_empty()).unwrap_or(false) {
                cells[..cells.len() - 1].iter().map(|c| c.trim()).collect()
            } else {
                cells.iter().map(|c| c.trim()).collect()
            }
        })
        .collect();

    // Build HTML table with inline styles (email compatibility).
    // IMPORTANT: No newlines in output — `markdown_to_simple_html` converts
    // newlines to `<br>` tags, which would inject whitespace inside the table.
    let mut html = String::from(
        r#"<table style="border-collapse: collapse; width: 100%; margin: 16px 0; font-size: 14px;"><thead><tr style="background-color: #F5F3EF; border-bottom: 2px solid #E8E5DE;">"#,
    );

    for header in &headers {
        html.push_str(&format!(
            "<th style=\"padding: 12px 16px; text-align: left; font-weight: 600;\">{header}</th>"
        ));
    }

    html.push_str("</tr></thead><tbody>");

    for (i, row) in rows.iter().enumerate() {
        let bg = if i % 2 == 0 { "#FFFFFF" } else { "#F5F3EF" };
        html.push_str(&format!(
            "<tr style=\"background-color: {bg}; border-bottom: 1px solid #E8E5DE;\">"
        ));
        for cell in row {
            html.push_str(&format!(
                "<td style=\"padding: 10px 16px;\">{cell}</td>"
            ));
        }
        html.push_str("</tr>");
    }

    html.push_str("</tbody></table>");
    html
}

/// Convert basic markdown to simple HTML suitable for email.
///
/// Handles: tables, bold, italic, headers, bullet and numbered lists,
/// inline code, links, horizontal rules, and line breaks.
fn markdown_to_simple_html(text: &str) -> String {
    // Escape agent text before generating any markup. Generated chart HTML
    // is inserted separately by email_html_with_charts.
    let text = RE_YAML_CHART.replace_all(text, "[Chart available - view in Kyomi]");
    let text = escape_html(&text);
    // Convert markdown tables to HTML before other processing.
    let mut result = RE_TABLE
        .replace_all(&text, |caps: &regex::Captures| {
            markdown_table_to_html(&caps[1])
        })
        .into_owned();

    // Bold: **text** -> <strong>text</strong>
    // We use a placeholder to avoid the italic regex from matching the bold markers.
    result = RE_BOLD
        .replace_all(&result, "\x01STRONG_START\x01$1\x01STRONG_END\x01")
        .into_owned();

    // Italic: *text* -> <em>text</em> (safe now that bold markers are replaced)
    result = RE_ITALIC.replace_all(&result, "<em>$1</em>").into_owned();

    // Restore bold markers
    result = result.replace("\x01STRONG_START\x01", "<strong>");
    result = result.replace("\x01STRONG_END\x01", "</strong>");

    // Headers: ### -> h4, ## -> h3, # -> h2
    result = RE_H3.replace_all(&result, "<h4>$1</h4>").into_owned();
    result = RE_H2.replace_all(&result, "<h3>$1</h3>").into_owned();
    result = RE_H1.replace_all(&result, "<h2>$1</h2>").into_owned();

    // Numbered list items: wrap consecutive runs in <ol>
    result = RE_NUMBERED_LIST
        .replace_all(&result, |caps: &regex::Captures| {
            let items_str = &caps[0];
            let lis: String = items_str
                .lines()
                .map(|line| {
                    // Strip leading "N. " prefix
                    let content = line
                        .find(". ")
                        .map(|pos| &line[pos + 2..])
                        .unwrap_or(line);
                    format!("<li>{content}</li>")
                })
                .collect::<Vec<_>>()
                .join("");
            format!("<ol>{lis}</ol>")
        })
        .into_owned();

    // Bullet list items: - item -> <ul><li>item</li></ul>
    // We wrap each run of consecutive list items in a single <ul> block.
    result = RE_LIST
        .replace_all(&result, |caps: &regex::Captures| {
            let items_str = &caps[0];
            let items: Vec<&str> = items_str.lines().collect();
            let lis: String = items
                .iter()
                .map(|line| {
                    let content = line.strip_prefix("- ").unwrap_or(line);
                    format!("<li>{content}</li>")
                })
                .collect::<Vec<_>>()
                .join("");
            format!("<ul>{lis}</ul>")
        })
        .into_owned();

    // Inline code: `code` -> <code>code</code>
    result = RE_INLINE_CODE.replace_all(&result, "<code>$1</code>").into_owned();

    // Links: [text](url) -> <a href="url">text</a>
    result = RE_LINK
        .replace_all(&result, |caps: &regex::Captures| {
            let url = &caps[2];
            if kyomi_types::text::safe_markdown_url(url, false) {
                format!(r#"<a href="{url}">{}</a>"#, &caps[1])
            } else {
                caps[1].to_string()
            }
        })
        .into_owned();

    // Horizontal rules: --- -> <hr>
    result = RE_HR
        .replace_all(
            &result,
            r#"<hr style="border: none; border-top: 1px solid #E8E5DE; margin: 24px 0;">"#,
        )
        .into_owned();

    // Paragraph breaks (double newline -> </p><p>)
    result = result.replace("\n\n", "</p><p>");

    // Single newlines -> <br>
    result = result.replace('\n', "<br>");

    format!("<p>{result}</p>")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "alert_email_gate_tests.rs"]
mod alert_email_gate_tests;

#[cfg(test)]
#[path = "alert_mcp_tests.rs"]
mod mcp_tests;

#[cfg(test)]
#[path = "alert_html_tests.rs"]
mod html_safety_tests;

#[cfg(test)]
#[path = "alert_timeout_tests.rs"]
mod timeout_tests;

#[cfg(test)]
#[path = "alert_failure_email_tests.rs"]
mod failure_email_tests;

#[cfg(test)]
mod tests {
    use super::*;

    // -- Preview truncation --
    //
    // `truncate_preview` lives in `kyomi_types::text` (originally introduced
    // here in KYO-211, moved to `kyomi-types` in KYO-241 so `kyomi-auth` and
    // the WASM-side `kyomi-ui` can share it too). See
    // `kyomi_types::text::tests` for coverage.

    // -- Push notification content --

    #[test]
    fn a_push_notification_says_only_the_watch_name_and_summary() {
        let watch = Watch {
            watch_id: "watch-1".into(),
            workspace_id: "ws-1".into(),
            created_by: "user-1".into(),
            name: "Revenue Monitor".into(),
            prompt: "secret prompt".into(),
            schedule: "0 9 * * *".into(),
            timezone: None,
            mode: WatchMode::Alert,
            datasource_hints: None,
            queries: None,
            alert_emails: None,
            alert_emails_enabled: false,
            enabled: true,
            last_run_at: None,
            last_run_status: None,
            next_run_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };

        let payload = push_payload(&watch, 7, "Revenue dropped", WatchMode::Alert);
        assert_eq!(payload.title, "Revenue Monitor");
        assert_eq!(payload.body, "Revenue dropped");
        assert_eq!(payload.url, "/inbox?alert=7&workspace=ws-1");

        // Without a summary there is nothing short to show; the alert's full
        // text is never put on a lock screen in its place.
        let payload = push_payload(&watch, 7, "", WatchMode::Report);
        assert_eq!(payload.body, "");
        assert_eq!(payload.notification_type, "watch_report");
    }

    // -- Email template building --

    #[test]
    fn email_alert_mode() {
        let (subject, html) = build_watch_alert_email(
            "user@example.com",
            "Revenue Monitor",
            "Revenue Down 15%",
            "Revenue dropped significantly",
            123,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );

        assert!(subject.contains("Revenue Down 15%"));
        assert!(subject.contains("🔔"));
        assert!(html.contains("Revenue Monitor"));
        assert!(html.contains("Revenue dropped significantly"));
        assert!(html.contains("View Full Alert in Kyomi"));
        assert!(html.contains("alert=123"));
    }

    #[test]
    fn email_report_mode() {
        let (subject, html) = build_watch_alert_email(
            "user@example.com",
            "Daily Report",
            "Daily Summary",
            "Sales: $100K",
            456,
            "https://app.kyomi.ai",
            None,
            WatchMode::Report,
        );

        assert!(subject.contains("📊"));
        assert!(subject.contains("Daily Summary"));
        assert!(html.contains("report"));
        assert!(html.contains("#059669")); // Green accent for reports
    }

    #[test]
    fn email_with_different_configurer() {
        let (_, html) = build_watch_alert_email(
            "recipient@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            Some("admin@example.com"),
            WatchMode::Alert,
        );

        assert!(html.contains("admin@example.com configured"));
    }

    #[test]
    fn email_with_same_configurer() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            Some("user@example.com"),
            WatchMode::Alert,
        );

        assert!(html.contains("You configured"));
    }

    #[test]
    fn email_empty_title_uses_watch_name() {
        let (subject, _) = build_watch_alert_email(
            "user@example.com",
            "My Watch",
            "",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );

        assert!(subject.contains("Alert: My Watch"));
    }

    // -- Markdown to HTML --

    #[test]
    fn markdown_to_html_bold() {
        let result = markdown_to_simple_html("This is **bold** text");
        assert!(result.contains("<strong>bold</strong>"));
    }

    #[test]
    fn markdown_to_html_headers() {
        let result = markdown_to_simple_html("## My Header");
        assert!(result.contains("<h3>My Header</h3>"));
    }

    #[test]
    fn markdown_to_html_list_items() {
        let result = markdown_to_simple_html("- Item one\n- Item two");
        assert!(result.contains("<ul><li>Item one</li><li>Item two</li></ul>"));
    }

    #[test]
    fn markdown_to_html_inline_code() {
        let result = markdown_to_simple_html("Use `SELECT * FROM table`");
        assert!(result.contains("<code>SELECT * FROM table</code>"));
    }

    #[test]
    fn markdown_to_html_links() {
        let result = markdown_to_simple_html("[Kyomi](https://kyomi.ai)");
        assert!(result.contains(r#"<a href="https://kyomi.ai">Kyomi</a>"#));
    }

    #[test]
    fn markdown_to_html_paragraph_breaks() {
        let result = markdown_to_simple_html("First paragraph\n\nSecond paragraph");
        assert!(result.contains("</p><p>"));
    }

    // -- Additional markdown_to_simple_html edge cases --

    #[test]
    fn markdown_to_html_italic() {
        let result = markdown_to_simple_html("This is *italic* text");
        assert!(result.contains("<em>italic</em>"));
    }

    #[test]
    fn markdown_to_html_bold_and_italic() {
        let result = markdown_to_simple_html("This is **bold** and *italic* text");
        assert!(result.contains("<strong>bold</strong>"));
        assert!(result.contains("<em>italic</em>"));
    }

    #[test]
    fn markdown_to_html_single_newline_becomes_br() {
        let result = markdown_to_simple_html("Line one\nLine two");
        assert!(result.contains("<br>"));
    }

    #[test]
    fn markdown_to_html_h1_header() {
        let result = markdown_to_simple_html("# Top Level Header");
        assert!(result.contains("<h2>Top Level Header</h2>"));
    }

    #[test]
    fn markdown_to_html_h3_header() {
        let result = markdown_to_simple_html("### Sub Header");
        assert!(result.contains("<h4>Sub Header</h4>"));
    }

    #[test]
    fn markdown_to_html_empty_string() {
        let result = markdown_to_simple_html("");
        assert_eq!(result, "<p></p>");
    }

    #[test]
    fn markdown_to_html_plain_text_wrapped_in_p() {
        let result = markdown_to_simple_html("Just plain text");
        assert!(result.starts_with("<p>"));
        assert!(result.ends_with("</p>"));
        assert!(result.contains("Just plain text"));
    }

    // -- Markdown table conversion --

    #[test]
    fn markdown_table_basic() {
        let table = "| Name | Value |\n|------|-------|\n| Revenue | $100K |\n| Users | 500 |";
        let result = markdown_to_simple_html(table);
        assert!(result.contains("<table"));
        assert!(result.contains("<th"));
        assert!(result.contains("Name"));
        assert!(result.contains("Value"));
        assert!(result.contains("<td"));
        assert!(result.contains("$100K"));
        assert!(result.contains("500"));
    }

    #[test]
    fn markdown_table_with_surrounding_text() {
        let input = "Here are the results:\n\n| Metric | Value |\n|--------|-------|\n| Sales | $50K |\n\nAs shown above.";
        let result = markdown_to_simple_html(input);
        assert!(result.contains("<table"));
        assert!(result.contains("Sales"));
        assert!(result.contains("Here are the results"));
        assert!(result.contains("As shown above"));
    }

    #[test]
    fn markdown_table_alternating_row_colors() {
        let table = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n| 5 | 6 |";
        let result = markdown_table_to_html(table);
        assert!(result.contains("#FFFFFF")); // Even rows
        assert!(result.contains("#F5F3EF")); // Odd rows
        // color is now in the stylesheet dark-mode rule, not inline — no color: assertion
        assert!(result.contains("<td style=\"padding: 10px 16px;\"")); // Layout-only inline style
    }

    #[test]
    fn markdown_table_header_styling() {
        let table = "| Col1 | Col2 |\n|------|------|\n| a | b |";
        let result = markdown_table_to_html(table);
        assert!(result.contains("background-color: #F5F3EF")); // Header bg
        assert!(result.contains("border-bottom: 2px solid #E8E5DE")); // Header border
        assert!(result.contains("font-weight: 600")); // Header font
    }

    #[test]
    fn markdown_table_trailing_whitespace() {
        // LLMs sometimes add trailing whitespace after |
        let table = "| Name | Value |  \n|------|-------|  \n| A | B |  \n";
        let result = markdown_to_simple_html(table);
        assert!(result.contains("<table"));
        assert!(result.contains("Name"));
    }

    #[test]
    fn markdown_table_not_a_table() {
        let not_table = "Just regular text with | pipe chars";
        let result = markdown_to_simple_html(not_table);
        assert!(!result.contains("<table"));
    }

    #[test]
    fn markdown_table_no_br_tags_inside() {
        // Regression: markdown_to_simple_html was converting newlines inside
        // table HTML to <br> tags, creating huge white space in emails.
        let input = "Results:\n\n| Metric | Value |\n|--------|-------|\n| Sales | $50K |\n| Users | 100 |\n\nEnd.";
        let result = markdown_to_simple_html(input);
        // Extract the table HTML
        let table_start = result.find("<table").expect("should contain table");
        let table_end = result.find("</table>").expect("should contain /table") + 8;
        let table_html = &result[table_start..table_end];
        assert!(
            !table_html.contains("<br>"),
            "Table HTML should not contain <br> tags, got: {table_html}"
        );
    }

    // -- Numbered lists --

    #[test]
    fn markdown_numbered_list() {
        let result = markdown_to_simple_html("1. First item\n2. Second item\n3. Third item");
        assert!(result.contains("<ol>"));
        assert!(result.contains("<li>First item</li>"));
        assert!(result.contains("<li>Second item</li>"));
        assert!(result.contains("<li>Third item</li>"));
    }

    // -- Horizontal rules --

    #[test]
    fn markdown_horizontal_rule() {
        let result = markdown_to_simple_html("Before\n\n---\n\nAfter");
        assert!(result.contains("<hr"));
        assert!(result.contains("border-top: 1px solid #E8E5DE"));
    }

    // -- Additional email template edge cases --

    #[test]
    fn email_accent_color_alert_is_amber() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        assert!(html.contains("#d97706")); // Amber accent border
        assert!(html.contains("#fffbeb")); // Warm amber background
    }

    #[test]
    fn email_accent_color_report_is_green() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Report",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Report,
        );
        assert!(html.contains("#059669")); // Green accent border
        assert!(html.contains("#ecfdf5")); // Light green background
    }

    #[test]
    fn email_design_system_compliance() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        // Button uses primary color (#d97706), not dark (#111827)
        assert!(html.contains("background-color: #d97706"));
        // Header has border-bottom using warm token
        assert!(html.contains("border-bottom: 1px solid #E8E5DE"));
        // Footer has privacy and terms links
        assert!(html.contains("kyomi.ai/privacy"));
        assert!(html.contains("kyomi.ai/terms"));
    }

    #[test]
    fn email_dark_mode_media_query_present() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        assert!(html.contains("@media (prefers-color-scheme: dark)"));
        assert!(html.contains("background-color: #12100F !important"));
        assert!(html.contains("color: #F5F3EF !important"));
    }

    #[test]
    fn email_dark_mode_chart_swap_rules_present() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        // The chart variant swap rules live inside the dark media query so
        // charts follow the same client support matrix as the rest of the
        // email's dark styling.
        let dark_block = html
            .split("@media (prefers-color-scheme: dark)")
            .nth(1)
            .expect("dark media query present");
        assert!(dark_block.contains(".chart-light { display: none !important; }"));
        assert!(dark_block.contains(".chart-dark { display: block !important;"));
    }

    #[test]
    fn chart_img_html_dual_variant() {
        let html = build_chart_img_html("chart_0_light_abc123", Some("chart_0_dark_abc123"), "Revenue");
        // Light variant visible by default, dark variant hidden until the
        // media query swaps them.
        assert!(html.contains(r#"<div class="chart-light"><img src="cid:chart_0_light_abc123""#));
        assert!(html.contains(r#"<div class="chart-dark" style="display: none; max-height: 0; overflow: hidden; mso-hide: all;"#));
        assert!(html.contains("cid:chart_0_dark_abc123"));
        // Classic Outlook (Word engine) ignores display:none on images — the
        // conditional comment hides the dark variant from it entirely.
        assert!(html.contains("<!--[if !mso]><!-->"));
        assert!(html.contains("<!--<![endif]-->"));
        // 2x-density bitmap pinned to its CSS display size.
        assert!(html.contains(r#"width="600""#));
        assert!(html.contains("max-width: 600px"));
        // markdown_to_simple_html converts newlines to <br> — the block must
        // stay on one line to survive that pass.
        assert!(!html.contains('\n'));
        // The chart's title is drawn inside the PNG, never repeated as a
        // caption below it (which would show the title twice).
        assert!(!html.contains("<p class=\"attribution\""));
        assert!(!html.contains(">Revenue</p>"));
        assert!(html.contains(r#"alt="Revenue""#));
        // Centered via a bulletproof-email table (Apple Mail ignores text-align
        // on the oversized 2x cid: PNG attachment — KYO-117).
        assert!(html.contains(r#"<table role="presentation" align="center""#));
        assert!(html.contains(r#"<td align="center">"#));
        assert!(!html.contains("text-align: center"));
    }

    #[test]
    fn chart_img_html_light_only_fallback() {
        let html = build_chart_img_html("chart_1_light_def456", None, "Orders");
        assert!(html.contains("cid:chart_1_light_def456"));
        assert!(!html.contains("chart-dark"));
        assert!(!html.contains("[if !mso]"));
    }

    #[test]
    fn chart_img_html_escapes_title() {
        let html = build_chart_img_html(
            "chart_0_light_aaa",
            None,
            r#"Q1 "Revenue" <by> Region & Channel"#,
        );
        assert!(html.contains("Q1 &quot;Revenue&quot; &lt;by&gt; Region &amp; Channel"));
        assert!(!html.contains(r#"alt="Q1 "Revenue""#));
    }

    #[test]
    fn email_color_scheme_meta_tag_includes_dark() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        assert!(html.contains(r#"content="light dark""#));
        assert!(html.contains("color-scheme: light dark"));
    }

    #[test]
    fn email_contains_view_url_with_execution_id() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            777,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        assert!(html.contains("https://app.kyomi.ai/inbox?alert=777"));
    }

    // -- process_message_for_email --

    pub(super) fn dummy_mcp() -> McpAuthorizer {
        McpAuthorizer::production(kyomi_core::datasource_registry::Deployment::KyomiCloud)
            .expect("MCP transport")
    }

    /// Build a dummy `QueryContext` for tests where chart data resolution is
    /// never actually triggered (e.g., empty renderer URL → all charts become
    /// placeholders).  The PgPool is created lazily and never connects.
    pub(super) fn dummy_query_ctx() -> QueryContext {
        let pg = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://fake:fake@localhost/fake")
            .expect("connect_lazy should not fail");
        QueryContext {
            db: kyomi_core::DbPool::Postgres(pg),
            user_id: "test-user".into(),
            workspace_id: "test-workspace".into(),
            encryption_key: Arc::new([0u8; 32]),
            config: Arc::new(kyomi_core::Config::test_config()),
            connect_registry: None,
        }
    }

    #[tokio::test]
    async fn process_message_no_charts() {
        let message = "Revenue is down **15%** this week.";
        let ctx = dummy_query_ctx();
        let (html, images) = process_message_for_email(message, &ctx, &dummy_mcp()).await;
        assert!(images.is_empty());
        assert!(html.contains("<strong>15%</strong>"));
        assert!(html.contains("Revenue is down"));
    }

    #[tokio::test]
    async fn process_message_chartml_becomes_placeholder_without_renderer() {
        let message = "Revenue is down.\n```chartml\ntype: chart\nversion: 1\n```\nSee chart above.";
        let ctx = dummy_query_ctx();
        let (html, images) = process_message_for_email(message, &ctx, &dummy_mcp()).await;
        assert!(images.is_empty());
        assert!(!html.contains("chartml"));
        assert!(html.contains("[Chart available - view in Kyomi]"));
        assert!(html.contains("Revenue is down"));
        assert!(html.contains("See chart above"));
    }

    #[tokio::test]
    async fn process_message_yaml_chart_becomes_placeholder() {
        let message = "Results:\n```yaml\ntype: chart\nvisualize:\n  type: bar\n```\nEnd.";
        let ctx = dummy_query_ctx();
        let (html, images) = process_message_for_email(message, &ctx, &dummy_mcp()).await;
        assert!(images.is_empty());
        assert!(!html.contains("yaml"));
        assert!(html.contains("[Chart available - view in Kyomi]"));
    }

    #[tokio::test]
    async fn process_message_preserves_normal_text() {
        let message = "No charts here, just text.";
        let ctx = dummy_query_ctx();
        let (html, images) = process_message_for_email(message, &ctx, &dummy_mcp()).await;
        assert!(images.is_empty());
        assert!(html.contains("No charts here, just text."));
    }

    #[tokio::test]
    async fn process_message_removes_component_only_chartml_fences_without_placeholder() {
        let message = concat!(
            "Before.\n",
            "```chartml\ntype: style\nversion: 1\nname: compact\nheight: 275\n```\n",
            "```chartml\ntype: config\nversion: 1\nstyle: compact\n```\n",
            "After.",
        );
        let ctx = dummy_query_ctx();
        let (html, images) = process_message_for_email(message, &ctx, &dummy_mcp()).await;
        assert!(images.is_empty());
        assert!(!html.contains("[Chart available - view in Kyomi]"));
        assert!(!html.contains("chartml"));
        assert!(html.contains("Before."));
        assert!(html.contains("After."));
    }

    #[tokio::test]
    async fn process_message_component_only_fences_do_not_consume_chart_limit() {
        let message = concat!(
            "```chartml\ntype: style\nversion: 1\nname: compact\nheight: 275\n```\n",
            "```chartml\ntype: style\nversion: 1\nname: wide\nheight: 320\n```\n",
            "```chartml\ntype: config\nversion: 1\nstyle: wide\n```\n",
            "```chartml\ntype: chart\nversion: 1\ntitle: Alert Revenue\nstyle: compact\n",
            "data:\n  provider: inline\n  rows:\n",
            "    - { month: Jan, revenue: 10 }\n",
            "    - { month: Feb, revenue: 20 }\n",
            "visualize:\n  type: bar\n  columns: month\n  rows: revenue\n```",
        );
        let ctx = dummy_query_ctx();
        let (html, images) = process_message_for_email(message, &ctx, &dummy_mcp()).await;
        assert_eq!(images.len(), 2, "the single chart gets light and dark PNGs");
        assert!(
            !html.contains("[Chart available - view in Kyomi]"),
            "three component-only fences must not consume the chart limit"
        );
        assert!(html.contains("cid:chart_0_light_"));
        assert!(html.contains("alt=\"Alert Revenue\""));
    }

    #[tokio::test]
    async fn process_message_applies_cross_fence_named_style_to_chart() {
        let message = concat!(
            "```chartml\ntype: style\nversion: 1\nname: compact\nheight: 275\n```\n",
            "```chartml\ntype: config\nversion: 1\nstyle: compact\n```\n",
            "```chartml\ntype: chart\nversion: 1\ntitle: Alert Revenue\nstyle: compact\n",
            "data:\n  provider: inline\n  rows:\n",
            "    - { month: Jan, revenue: 10 }\n",
            "    - { month: Feb, revenue: 20 }\n",
            "visualize:\n  type: bar\n  columns: month\n  rows: revenue\n```",
        );
        let ctx = dummy_query_ctx();
        let (html, images) = process_message_for_email(message, &ctx, &dummy_mcp()).await;
        assert_eq!(images.len(), 2, "light and dark chart PNGs rendered");
        assert!(!html.contains("[Chart available - view in Kyomi]"));
        assert!(html.contains("cid:chart_0_light_"));
        assert!(html.contains("alt=\"Alert Revenue\""));
    }

    #[test]
    fn email_subject_emoji_for_alert() {
        let (subject, _) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Title",
            "msg",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        assert!(subject.starts_with("🔔"));
    }

    #[test]
    fn email_subject_emoji_for_report() {
        let (subject, _) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Title",
            "msg",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Report,
        );
        assert!(subject.starts_with("📊"));
    }

    #[test]
    fn email_has_kyomi_branding() {
        let (_, html) = build_watch_alert_email(
            "user@example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            None,
            WatchMode::Alert,
        );
        assert!(html.contains("cid:kyomi_logo\""));
        assert!(html.contains("class=\"logo-img\""));
        assert!(html.contains("alt=\"Kyomi\""));
        assert!(html.contains("https://kyomi.ai"));
        assert!(html.contains("class=\"header\""));
    }

    #[test]
    fn email_case_insensitive_configurer_match() {
        let (_, html) = build_watch_alert_email(
            "User@Example.com",
            "Watch",
            "Alert",
            "Message",
            1,
            "https://app.kyomi.ai",
            Some("user@example.com"),
            WatchMode::Alert,
        );
        // Case-insensitive: should show "You configured" since emails match
        assert!(html.contains("You configured"));
    }

    #[test]
    fn email_chart_limits_match_python() {
        assert_eq!(MAX_EMAIL_CHARTS, 3);
    }

    // -- Metric email HTML rendering --

    #[test]
    fn metric_email_html_with_label_value_and_trend() {
        use serde_json::json;

        let spec = json!({
            "title": "Revenue",
            "visualize": {
                "type": "metric",
                "value": "total",
                "format": "$,.0f",
                "label": "Total Revenue",
                "compareWith": "prev_total",
                "invertTrend": false
            },
            "data": {
                "rows": [
                    {"total": 150000, "prev_total": 120000}
                ]
            }
        });

        let html = render_metric_email_html(&spec);
        assert!(html.contains("Total Revenue"), "should contain label");
        assert!(html.contains("$150,000"), "should contain formatted value");
        assert!(html.contains("25.0%"), "should contain trend percentage");
        assert!(html.contains("&#9650;"), "should contain up arrow for positive trend");
        assert!(html.contains("#059669"), "should use green for positive trend");
    }

    #[test]
    fn a_formatted_metric_shows_the_word_as_the_browser_does_and_no_trend() {
        for (word, text) in [("NaN", "$NaN"), ("inf", "$inf"), ("-inf", "-$inf")] {
            let html = render_metric_email_html(&serde_json::json!({
                "visualize": {
                    "type": "metric",
                    "value": "total",
                    "format": "$,.0f",
                    "compareWith": "previous"
                },
                "data": {"rows": [{"total": word, "previous": 100}]}
            }));
            assert!(html.contains(&format!(">{text}</p>")), "{html}");
            assert!(!html.contains("vs previous"), "{html}");
        }
    }

    #[test]
    fn metric_email_html_empty_data_shows_no_data() {
        use serde_json::json;

        let spec = json!({
            "title": "Users",
            "visualize": {
                "type": "metric",
                "value": "count",
                "label": "Active Users"
            },
            "data": {
                "rows": []
            }
        });

        let html = render_metric_email_html(&spec);
        assert!(html.contains("No data"), "should show 'No data' for empty rows");
        assert!(html.contains("Active Users"), "should still show label");
    }

    #[test]
    fn metric_email_html_invert_trend_flips_color() {
        use serde_json::json;

        // Error rate went up — invertTrend makes that negative (red)
        let spec = json!({
            "title": "Error Rate",
            "visualize": {
                "type": "metric",
                "value": "rate",
                "format": ".1%",
                "label": "Error Rate",
                "compareWith": "prev_rate",
                "invertTrend": true
            },
            "data": {
                "rows": [
                    {"rate": 0.05, "prev_rate": 0.03}
                ]
            }
        });

        let html = render_metric_email_html(&spec);
        // 66.7% increase, but invertTrend=true → negative = red
        assert!(html.contains("#DC2626"), "should use red when invertTrend flips positive change");
        assert!(html.contains("&#9650;"), "arrow reflects raw pct_change direction (up for positive)");
    }

    #[test]
    fn metric_email_html_no_newlines() {
        use serde_json::json;

        let spec = json!({
            "title": "MRR",
            "visualize": {
                "type": "metric",
                "value": "mrr",
                "format": "$,.0f",
                "label": "Monthly Recurring Revenue",
                "compareWith": "prev_mrr",
                "invertTrend": false
            },
            "data": {
                "rows": [
                    {"mrr": 50000, "prev_mrr": 45000}
                ]
            }
        });

        let html = render_metric_email_html(&spec);
        assert!(!html.contains('\n'), "output must contain no newlines to survive markdown_to_simple_html");
    }

    #[test]
    fn metric_email_html_uses_table_layout() {
        use serde_json::json;

        let spec = json!({
            "title": "Count",
            "visualize": {
                "type": "metric",
                "value": "n",
                "label": "Total"
            },
            "data": {
                "rows": [{"n": 42}]
            }
        });

        let html = render_metric_email_html(&spec);
        assert!(html.contains("<table"), "should use table-based layout for email compatibility");
        assert!(html.contains("role=\"presentation\""), "should use presentation role for accessibility");
    }

    #[test]
    fn metric_email_html_escapes_user_text() {
        use serde_json::json;

        let spec = json!({
            "title": "Revenue <Q1>",
            "visualize": {
                "type": "metric",
                "value": "total",
                "label": "Revenue \"Q1\" & More"
            },
            "data": {
                "rows": [{"total": 100}]
            }
        });

        let html = render_metric_email_html(&spec);
        assert!(html.contains("&amp;"), "should escape ampersands in label");
        assert!(html.contains("&quot;"), "should escape quotes in label");
    }
}
