// SPDX-License-Identifier: AGPL-3.0-or-later
//! Saving a dashboard whose charts read from MCP connections, through the
//! dashboard service every save path uses, on both databases.
use kyomi_core::models::DocType;
use kyomi_types::mcp_connection::{McpAuthKind, McpCredentialMode, NewMcpConnection};

use crate::dashboard_service::{
    CreateDashboardParams, UpdateDashboardParams, create_dashboard_with_context, get_dashboard,
    update_dashboard_with_snapshot,
};
use crate::mcp_connection_service::create_connection;
use crate::mcp_connection_service::tests::{Fixture, on_both_databases};
use crate::middleware::AuthUser;

/// A connection to a server that does not exist: saving must not look for it.
async fn connect(f: &Fixture, admin: &AuthUser, name: &str) {
    create_connection(
        &f.db,
        admin,
        kyomi_core::datasource_registry::Deployment::KyomiCloud,
        NewMcpConnection {
            name: name.into(),
            slug: None,
            endpoint: "https://mcp.invalid/mcp".into(),
            auth_kind: McpAuthKind::Bearer,
            credential_mode: McpCredentialMode::Private,
        },
    )
    .await
    .unwrap();
}

fn chart(data: &str) -> String {
    format!(
        "# Board\n\n```chartml\ntype: chart\nversion: 1\ndata:\n{data}\nvisualize:\n  type: table\n```\n"
    )
}

fn source(connection: &str) -> String {
    chart(&format!(
        "  mcp: {connection}\n  tool: list_issues\n  result: {{ format: records }}"
    ))
}

async fn create(f: &Fixture, content: &str) -> kyomi_core::Result<String> {
    let user = f.a.user_id.clone();
    create_dashboard_with_context(CreateDashboardParams {
        db: &f.db,
        user_id: &user,
        workspace_id: &f.ws,
        title: "Board",
        content,
        doc_type: DocType::Dashboard,
        embed: None,
        validation_context: None,
    })
    .await
}

async fn update(f: &Fixture, dashboard_id: &str, content: &str) -> kyomi_core::Result<()> {
    update_dashboard_with_snapshot(
        UpdateDashboardParams {
            db: &f.db,
            embed: None,
            dashboard_id,
            workspace_id: &f.ws,
            user_id: &f.a.user_id,
            title: None,
            content: Some(content),
            change_summary: None,
            expected_content_hash: None,
            copilot_receipt: None,
        },
        None,
    )
    .await
    .map(|_| ())
}

async fn stored(f: &Fixture, dashboard_id: &str) -> String {
    get_dashboard(&f.db, dashboard_id, &f.ws, &f.a.user_id)
        .await
        .unwrap()
        .expect("the dashboard")
        .content
}

fn refusal<T: std::fmt::Debug>(result: kyomi_core::Result<T>) -> String {
    match result {
        Err(kyomi_core::Error::BadRequest(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Dashboards refer to the workspace the fixture removes.
async fn cleanup(f: Fixture) {
    kyomi_core::db_execute!(f.db, "DELETE FROM dashboards WHERE workspace_id = $1", &f.ws)
        .unwrap();
    f.cleanup().await;
}

on_both_databases!(a_chart_of_an_existing_connection_is_saved_without_calling_it);
async fn a_chart_of_an_existing_connection_is_saved_without_calling_it(f: Fixture) {
    connect(&f, &f.admin, "trakkt").await;
    let id = create(&f, &source("trakkt")).await.unwrap();
    let edited = source("trakkt").replace("# Board", "# Edited");
    update(&f, &id, &edited).await.unwrap();
    assert_eq!(stored(&f, &id).await, edited);
    cleanup(f).await;
}

on_both_databases!(every_shape_of_source_must_name_a_connection_of_the_workspace);
async fn every_shape_of_source_must_name_a_connection_of_the_workspace(f: Fixture) {
    connect(&f, &f.admin, "trakkt").await;
    connect(&f, &f.outsider, "elsewhere").await;
    let saved = source("trakkt");
    let id = create(&f, &saved).await.unwrap();
    let named = chart(
        "  issues:\n    mcp: trakkt\n    tool: list_issues\n    result: { format: records }\n  \
         others:\n    mcp: missing\n    tool: list_issues\n    result: { format: records }",
    );
    let defaulted = "```chartml\ntype: params\nversion: 1\nname: filters\nparams:\n  - id: server\n    \
                     type: text\n    label: Server\n    default: missing\n```\n"
        .to_string()
        + &source("'{{server}}'");
    for content in [source("missing"), named, defaulted] {
        let expected = "No MCP connection named missing";
        assert_eq!(refusal(create(&f, &content).await), expected, "{content}");
        assert_eq!(refusal(update(&f, &id, &content).await), expected, "{content}");
    }
    assert_eq!(
        refusal(update(&f, &id, &source("elsewhere")).await),
        "No MCP connection named elsewhere"
    );
    assert_eq!(stored(&f, &id).await, saved);
    cleanup(f).await;
}

on_both_databases!(a_malformed_mcp_source_is_refused_with_the_reason);
async fn a_malformed_mcp_source_is_refused_with_the_reason(f: Fixture) {
    connect(&f, &f.admin, "trakkt").await;
    let whole = "  mcp: trakkt\n  tool: list_issues\n  result: { format: records }";
    for (from, to) in [
        ("\n  tool: list_issues", ""),
        ("\n  result: { format: records }", ""),
        ("format: records", "format: sheets"),
    ] {
        let reason = refusal(create(&f, &chart(&whole.replace(from, to))).await);
        assert!(reason.starts_with("Block 1"), "{reason}");
    }
    cleanup(f).await;
}
