// SPDX-License-Identifier: AGPL-3.0-or-later

//! Seeds a throwaway server database for checking MCP charts in a browser: one
//! workspace, its owner `a` and member `b` with passwords, and a shared and a
//! private token connection to `mcp_browser_server`, made through the services
//! the product uses. Only `a` is signed in to the private one. A Postgres
//! datasource `warehouse` over a `teams` table, in the same throwaway database,
//! is there to join with. Its dashboards are saved through the dashboard
//! service, with its save checks. Run it once the server has migrated the
//! database, with the server's environment.
//!
//! `… --example mcp_browser_seed -- --sign-in-b http://127.0.0.1:3239/mcp`
//! later signs `b` in to the private connection.
//!
//! `DATABASE_URL=… ENCRYPTION_KEY=… cargo run -p kyomi-mcp-test
//! --example mcp_browser_seed -- http://127.0.0.1:3239/mcp`

use kyomi_auth::chartml_validation::QueryContext;
use kyomi_auth::collection_service::{NewCollectionParams, add_dashboard, create_collection};
use kyomi_auth::dashboard_service::{CreateDashboardParams, create_dashboard_with_context};
use kyomi_auth::datasource_service::{CreateDatasourceParams, create_datasource};
use kyomi_auth::security_service::set_password;
use kyomi_auth::mcp_connection_service::{
    create_connection, list_connections, set_own_token, set_shared_token, usable_connections,
};
use kyomi_core::datasource_registry::Deployment;
use kyomi_core::enums::WorkspaceRole;
use kyomi_core::{DbPool, db_execute, env_name, env_vars};
use kyomi_mcp_test::auth_user;
use kyomi_types::mcp_connection::{McpAuthKind, McpCredentialMode, NewMcpConnection};

const WORKSPACE: &str = "ws-mcp-browser";
const PASSWORD: &str = "mcp-browser-check-password";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1).peekable();
    let sign_in_b = args.next_if(|arg| arg == "--sign-in-b").is_some();
    let endpoint = args
        .next()
        .ok_or("usage: mcp_browser_seed [--sign-in-b] <mcp endpoint>")?;
    let db = DbPool::connect(&env_vars::var(env_name!("DATABASE_URL"))?).await?;
    let key = kyomi_auth::encryption::derive_key(&env_vars::var(env_name!("ENCRYPTION_KEY"))?)?;
    kyomi_core::constants::load_with_fallback()?;
    if sign_in_b {
        return sign_in_second_user(&db, &endpoint, &key).await;
    }

    for (user_id, name) in [("usr-mcp-a", "a"), ("usr-mcp-b", "b")] {
        db_execute!(
            db,
            "INSERT INTO users (user_id, email, name, active, verified) \
             VALUES ($1, $2, $3, TRUE, TRUE)",
            user_id,
            format!("{name}@example.com"),
            name
        )?;
        set_password(&db, user_id, PASSWORD).await?;
    }
    db_execute!(
        db,
        "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ($1, $2, $3)",
        WORKSPACE,
        "MCP browser check",
        "usr-mcp-a"
    )?;
    for (user_id, role) in [("usr-mcp-a", "workspace_admin"), ("usr-mcp-b", "workspace_user")] {
        db_execute!(
            db,
            "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
             VALUES ($1, $2, $3, TRUE)",
            WORKSPACE,
            user_id,
            role
        )?;
    }

    let owner = auth_user("usr-mcp-a", WORKSPACE, WorkspaceRole::WorkspaceAdmin);
    for (name, mode) in [
        ("Team tracker", McpCredentialMode::Shared),
        ("Trakkt", McpCredentialMode::Private),
    ] {
        let connection = create_connection(
            &db,
            &owner,
            Deployment::SelfHosted,
            NewMcpConnection {
                name: name.into(),
                slug: None,
                endpoint: endpoint.clone(),
                auth_kind: McpAuthKind::Bearer,
                credential_mode: mode,
            },
        )
        .await?;
        let id = &connection.connection_id;
        match mode {
            McpCredentialMode::Shared => {
                set_shared_token(&db, &owner, id, &endpoint, "shared-token", &key).await?;
            }
            McpCredentialMode::Private => {
                set_own_token(&db, &owner, id, &endpoint, "token-a", &key).await?;
            }
        }
        println!("{name}: {}", connection.slug);
    }
    seed_warehouse(&db, &key).await?;
    seed_dashboards(&db, &key).await?;
    println!("Sign in as a@example.com or b@example.com, password {PASSWORD}");
    Ok(())
}

async fn sign_in_second_user(
    db: &DbPool,
    endpoint: &str,
    key: &[u8; 32],
) -> Result<(), Box<dyn std::error::Error>> {
    let user = auth_user("usr-mcp-b", WORKSPACE, WorkspaceRole::WorkspaceUser);
    let connection = usable_connections(db, WORKSPACE, "usr-mcp-b")
        .await?
        .into_iter()
        .find(|connection| connection.credential_mode == McpCredentialMode::Private)
        .ok_or("no private connection")?;
    let id = list_connections(db, &user)
        .await?
        .into_iter()
        .find(|listed| listed.slug == connection.slug)
        .ok_or("no private connection")?
        .connection_id;
    set_own_token(db, &user, &id, endpoint, "token-b", key).await?;
    println!("b is signed in to {}", connection.name);
    Ok(())
}

fn chart(title: &str, data: &str, visualize: &str) -> String {
    format!(
        "```chartml\ntype: chart\nversion: 1\ntitle: {title}\ndata:\n{data}\nvisualize:\n{visualize}\n```\n\n"
    )
}

/// One dashboard with each result shape, a join with the database and a chart
/// of the database alone; one with twelve charts of one connection; and one
/// joining two database sources.
async fn seed_dashboards(db: &DbPool, key: &[u8; 32]) -> Result<(), Box<dyn std::error::Error>> {
    let context = QueryContext {
        db: db.clone(),
        user_id: "usr-mcp-a".into(),
        workspace_id: WORKSPACE.into(),
        encryption_key: std::sync::Arc::new(*key),
        config: std::sync::Arc::new(kyomi_core::Config::from_env()),
        connect_registry: None,
    };
    let table = "  type: table";
    let bar = "  type: bar\n  columns: team\n  rows: open";
    let records = chart(
        "My issues (records)",
        "  mcp: trakkt\n  tool: list_issues\n  result: { format: records, path: issues }",
        table,
    );
    let columns_rows = chart(
        "Open by team (columns_rows)",
        "  mcp: team-tracker\n  tool: count_issues\n  result: { format: columns_rows }",
        bar,
    );
    let joined = chart(
        "Points by team lead (MCP joined with the database)",
        "  issues:\n    mcp: team-tracker\n    tool: list_issues\n    \
         result: { format: records, path: issues }\n  teams:\n    datasource: warehouse\n    \
         query: SELECT team, lead FROM teams\ntransform:\n  sql: |\n    \
         SELECT t.lead, SUM(i.points) AS points FROM issues i JOIN teams t ON i.team = t.team \
         GROUP BY t.lead ORDER BY t.lead",
        "  type: bar\n  columns: lead\n  rows: points",
    );
    let database = chart(
        "Teams (database only)",
        "  datasource: warehouse\n  query: SELECT team, lead FROM teams ORDER BY team",
        table,
    );
    let database_join = chart(
        "Name length by team (two database sources)",
        "  leads:\n    datasource: warehouse\n    query: SELECT team, lead FROM teams ORDER BY lead\n  \
         sizes:\n    datasource: warehouse\n    \
         query: SELECT team, length(lead) AS open FROM teams\ntransform:\n  sql: |\n    \
         SELECT l.team, s.open FROM leads l JOIN sizes s ON l.team = s.team ORDER BY l.team",
        bar,
    );
    let twelve: String = (1..=12)
        .map(|n| {
            chart(
                &format!("Chart {n}"),
                &format!(
                    "  mcp: team-tracker\n  tool: count_issues\n  arguments: {{ page: {n} }}\n  \
                     result: {{ format: columns_rows }}"
                ),
                bar,
            )
        })
        .collect();
    // A dashboard is shared with the workspace through a public collection.
    let shared = create_collection(NewCollectionParams {
        db,
        workspace_id: WORKSPACE,
        name: "Shared",
        description: None,
        color: None,
        is_public: true,
        doc_type: "dashboard",
        created_by: "usr-mcp-a",
    })
    .await?;
    for (title, content) in [
        ("MCP charts", format!("{records}{columns_rows}{joined}{database}")),
        ("Twelve MCP charts", twelve),
        ("Database join", database_join),
    ] {
        let id = create_dashboard_with_context(CreateDashboardParams {
            db,
            user_id: "usr-mcp-a",
            workspace_id: WORKSPACE,
            title,
            content: &content,
            doc_type: kyomi_core::models::DocType::Dashboard,
            embed: None,
            validation_context: Some(&context),
        })
        .await?;
        add_dashboard(db, &shared.id, &id, WORKSPACE, "usr-mcp-a", None).await?;
        println!("dashboard {title}: {id}");
    }
    Ok(())
}

/// The database source of the joined chart, reached with a password the
/// workspace shares, so both users can query it.
async fn seed_warehouse(db: &DbPool, key: &[u8; 32]) -> Result<(), Box<dyn std::error::Error>> {
    let url = url::Url::parse(&env_vars::var(env_name!("DATABASE_URL"))?)?;
    db_execute!(db, "CREATE TABLE teams (team TEXT PRIMARY KEY, lead TEXT NOT NULL)")?;
    for (team, lead) in [("Core", "Avery"), ("Data", "Blair"), ("Web", "Casey")] {
        db_execute!(db, "INSERT INTO teams (team, lead) VALUES ($1, $2)", team, lead)?;
    }
    create_datasource(
        db,
        CreateDatasourceParams {
            workspace_id: WORKSPACE,
            name: "warehouse",
            slug: Some("warehouse"),
            ds_type: "postgres",
            connection_config: serde_json::json!({
                "host": url.host_str(),
                "port": url.port(),
                "database": url.path().trim_start_matches('/'),
                "ssl_mode": "disable",
                "shared_credentials": true,
                "shared_username": url.username(),
                "shared_password": url.password(),
            }),
            connection_type: Some("direct"),
            encryption_key: key,
            deployment: Deployment::SelfHosted,
        },
    )
    .await?;
    Ok(())
}
