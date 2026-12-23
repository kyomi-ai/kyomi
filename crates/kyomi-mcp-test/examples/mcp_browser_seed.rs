// SPDX-License-Identifier: AGPL-3.0-or-later

//! Seeds a throwaway server database for checking MCP charts in a browser: one
//! workspace, its owner `a` and member `b` with passwords, and a shared and a
//! private token connection to `mcp_browser_server`, made through the services
//! the product uses. Only `a` is signed in to the private one. Run it once the
//! server has migrated the database.
//!
//! `DATABASE_URL=… ENCRYPTION_KEY=… cargo run -p kyomi-mcp-test
//! --example mcp_browser_seed -- http://127.0.0.1:3239/mcp`

use kyomi_auth::mcp_connection_service::{create_connection, set_own_token, set_shared_token};
use kyomi_core::datasource_registry::Deployment;
use kyomi_core::enums::WorkspaceRole;
use kyomi_core::{DbPool, db_execute};
use kyomi_mcp_test::auth_user;
use kyomi_types::mcp_connection::{McpAuthKind, McpCredentialMode, NewMcpConnection};

const WORKSPACE: &str = "ws-mcp-browser";
const PASSWORD: &str = "mcp-browser-check-password";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = std::env::args()
        .nth(1)
        .ok_or("usage: mcp_browser_seed <mcp endpoint>")?;
    let db = DbPool::connect(&std::env::var("DATABASE_URL")?).await?;
    let key = kyomi_auth::encryption::derive_key(&std::env::var("ENCRYPTION_KEY")?)?;
    kyomi_core::constants::load_with_fallback()?;
    let password = kyomi_auth::password::hash_password(PASSWORD)?;

    for (user_id, name) in [("usr-mcp-a", "a"), ("usr-mcp-b", "b")] {
        db_execute!(
            db,
            "INSERT INTO users (user_id, email, name, active, verified, password_hash) \
             VALUES ($1, $2, $3, TRUE, TRUE, $4)",
            user_id,
            format!("{name}@example.com"),
            name,
            &password
        )?;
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
    println!("Sign in as a@example.com or b@example.com, password {PASSWORD}");
    Ok(())
}
