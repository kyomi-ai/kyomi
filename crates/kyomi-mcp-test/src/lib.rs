// SPDX-License-Identifier: AGPL-3.0-or-later

//! What tests of the MCP connection tools share: a workspace with its members
//! on SQLite or Postgres, connections made through the real services, and an
//! injected transport standing for the MCP server.

pub mod oauth;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kyomi_auth::datasource_service::{CreateDatasourceParams, create_datasource};
use kyomi_auth::mcp_connection_oauth::McpAuthorizer;
use kyomi_auth::mcp_connection_service::{create_connection, set_own_token, set_shared_token};
use kyomi_auth::middleware::{AuthUser, WorkspaceContext};
use kyomi_core::datasource_registry::Deployment;
use kyomi_core::enums::{SubscriptionStatus, SubscriptionTier, WorkspaceRole};
use kyomi_core::{DbPool, db_execute};
use kyomi_mcp_client::{HttpRequest, HttpResponse, HttpTransport};
use kyomi_types::mcp_connection::{McpAuthKind, McpConnection, McpCredentialMode, NewMcpConnection};
use serde_json::{Value, json};

/// The key tokens are encrypted with.
pub const KEY: [u8; 32] = [41; 32];
const ENDPOINT: &str = "https://mcp.example.com/mcp";

/// One request the MCP server received.
#[derive(Clone, Debug)]
pub struct Seen {
    pub method: String,
    pub authorization: Option<String>,
    pub params: Value,
}

/// An MCP server of revision `2026-07-28` with the tools a test gives it.
#[derive(Default)]
pub struct FakeMcp {
    seen: Mutex<Vec<Seen>>,
    tools: Mutex<Vec<Value>>,
    results: Mutex<HashMap<String, Value>>,
    errors: Mutex<HashMap<String, String>>,
    answered_calls: Mutex<Option<usize>>,
    call_status: Mutex<Option<u16>>,
}

impl FakeMcp {
    pub fn set_tools(&self, tools: Vec<Value>) {
        *self.tools.lock().expect("tools") = tools;
    }
    /// What `tools/call` of `tool` answers.
    pub fn set_result(&self, tool: &str, result: Value) {
        self.results.lock().expect("results").insert(tool.into(), result);
    }
    /// Make `tools/call` of `tool` answer with a JSON-RPC error. The name
    /// `tools/list` does the same for the listing.
    pub fn set_error(&self, tool: &str, message: &str) {
        self.errors.lock().expect("errors").insert(tool.into(), message.into());
    }
    pub fn clear_error(&self, tool: &str) {
        self.errors.lock().expect("errors").remove(tool);
    }
    /// Answer the first `count` calls of `tools/call`, and never a later one.
    pub fn hold_calls_after(&self, count: usize) {
        *self.answered_calls.lock().expect("held") = Some(count);
    }
    /// Answer every `tools/call` with this HTTP status.
    pub fn refuse_calls(&self, status: u16) {
        *self.call_status.lock().expect("status") = Some(status);
    }
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }
    /// The `tools/call` requests received.
    pub fn calls(&self) -> Vec<Seen> {
        self.seen().into_iter().filter(|s| s.method == "tools/call").collect()
    }
    pub fn clear(&self) {
        self.seen.lock().expect("seen").clear();
    }
}

fn response(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        content_type: "application/json".into(),
        session_id: None,
        body: serde_json::to_vec(&body).expect("JSON"),
        www_authenticate: None,
        retry_after: None,
    }
}

#[async_trait]
impl HttpTransport for FakeMcp {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, kyomi_mcp_client::Error> {
        if request.method == reqwest::Method::DELETE {
            return Ok(response(204, Value::Null));
        }
        let body: Value = serde_json::from_slice(&request.body).expect("request JSON");
        let method = body["method"].as_str().unwrap_or_default().to_owned();
        let id = body["id"].clone();
        let params = body["params"].clone();
        self.seen.lock().expect("seen").push(Seen {
            method: method.clone(),
            authorization: request.authorization,
            params: params.clone(),
        });
        let result = |result: Value| response(200, json!({"jsonrpc": "2.0", "id": id, "result": result}));
        let error = |message: &str| {
            response(200, json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": message}}))
        };
        Ok(match method.as_str() {
            "server/discover" => result(json!({"supportedVersions": ["2026-07-28"]})),
            "tools/list" => match self.errors.lock().expect("errors").get("tools/list") {
                Some(message) => error(message),
                None => result(json!({"tools": *self.tools.lock().expect("tools")})),
            },
            "tools/call" => {
                if let Some(status) = *self.call_status.lock().expect("status") {
                    return Ok(response(status, Value::Null));
                }
                let held = *self.answered_calls.lock().expect("held");
                if held.is_some_and(|count| self.calls().len() > count) {
                    std::future::pending::<()>().await;
                }
                let tool = params["name"].as_str().unwrap_or_default();
                if let Some(message) = self.errors.lock().expect("errors").get(tool) {
                    error(message)
                } else {
                    result(
                        self.results
                            .lock()
                            .expect("results")
                            .get(tool)
                            .cloned()
                            .unwrap_or_else(|| json!({"content": [{"type": "text", "text": "ok"}]})),
                    )
                }
            }
            other => error(&format!("unexpected method {other}")),
        })
    }
}

/// Run each `async fn name(world: McpWorld)` against a world on SQLite and one
/// on Postgres.
#[macro_export]
macro_rules! on_both_databases {
    ($($name:ident),* $(,)?) => {
        mod sqlite {
            $(
                #[tokio::test]
                async fn $name() {
                    super::$name($crate::McpWorld::sqlite().await).await;
                }
            )*
        }
        mod postgres {
            $(
                #[tokio::test]
                async fn $name() {
                    if let Some(world) = $crate::McpWorld::postgres(stringify!($name)).await {
                        super::$name(world).await;
                    }
                }
            )*
        }
    };
}

/// A tool result carrying `value` as its structured content.
pub fn structured(value: Value) -> Value {
    json!({"structuredContent": value, "content": []})
}

/// A ` ```chartml ` block holding one chart.
pub fn chart_block(title: &str, data: &str, visualize: &str) -> String {
    format!(
        "```chartml\ntype: chart\nversion: 1\ntitle: {title}\ndata:\n{data}\n\
         visualize:\n{visualize}\n```\n\n"
    )
}

/// A `visualize` block drawing the issues' points as bars.
pub const ISSUE_BARS: &str = "  type: bar\n  columns: title\n  rows: points";

/// The `data` block of a chart reading `list_issues` on `connection`.
pub fn list_issues_source(connection: &str) -> String {
    format!(
        "  mcp: {connection}\n  tool: list_issues\n  result: {{ format: records, path: issues }}"
    )
}

/// A database source on `warehouse` whose points total 30.
pub const WAREHOUSE_POINTS: &str = "  datasource: warehouse\n  \
    query: \"SELECT * FROM (VALUES ('Gammaissue', 10), ('Deltaissue', 20)) AS t(title, points)\"";

/// A `visualize` block showing the `total` of [`totalled`].
pub const TOTAL_METRIC: &str = "  type: metric\n  value: total";

/// `source`, a `data` block, followed by a transform adding up its points.
pub fn totalled(source: &str) -> String {
    format!("{source}\ntransform:\n  sql: SELECT SUM(points) AS total FROM source")
}

/// The `data` block and transform of a chart joining the issues of `source`,
/// a single source's block, to their teams on `warehouse`.
pub fn joined_to_teams(source: &str) -> String {
    let source = source.replace('\n', "\n  ");
    format!(
        "  issues:\n  {source}\n  teams:\n    datasource: warehouse\n    query: \"SELECT * FROM (VALUES \
         ('Alphaissue', 'Crimson'), ('Betaissue', 'Indigo'), ('Gammaissue', 'Scarlet'), \
         ('Deltaissue', 'Violet')) AS t(title, team)\"\ntransform:\n  sql: SELECT i.title, t.team \
         FROM issues i JOIN teams t ON i.title = t.title ORDER BY i.title"
    )
}

/// The tool every world's server starts with.
pub fn list_issues_tool() -> Value {
    json!({
        "name": "list_issues",
        "description": "List issues",
        "inputSchema": {"type": "object", "properties": {"state": {"type": "string"}}}
    })
}

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// A signed-in member of a workspace, as the services take it.
pub fn auth_user(user_id: &str, workspace_id: &str, role: WorkspaceRole) -> AuthUser {
    AuthUser {
        user_id: user_id.into(),
        email: format!("{user_id}@test.local"),
        name: Some(user_id.into()),
        roles: Vec::new(),
        active: true,
        verified: true,
        workspace: WorkspaceContext {
            workspace_id: Some(workspace_id.into()),
            workspace_name: Some(workspace_id.into()),
            workspace_roles: vec![role],
            workspace_status: None,
            subscription_tier: SubscriptionTier::Free,
            subscription_status: SubscriptionStatus::Active,
            trial_ends_at: None,
            is_owner: false,
            billing_lapsed: false,
        },
        token_exp: None,
        token_jti: None,
    }
}

/// Two workspaces (`ws` with an admin and members `a` and `b`, `other_ws` with
/// an outsider), and a server for the connections made in them.
pub struct McpWorld {
    pub db: DbPool,
    pub ws: String,
    pub other_ws: String,
    pub admin: AuthUser,
    pub a: AuthUser,
    pub b: AuthUser,
    pub outsider: AuthUser,
    pub server: Arc<FakeMcp>,
    pub authorizer: Arc<McpAuthorizer>,
    sqlite_dir: Option<PathBuf>,
}

impl McpWorld {
    pub async fn sqlite() -> Self {
        let dir = std::env::temp_dir().join(unique("kyomi-mcp-test"));
        std::fs::create_dir(&dir).expect("temp dir");
        let db = DbPool::connect(&format!("sqlite://{}/kyomi.db?mode=rwc", dir.display()))
            .await
            .expect("sqlite");
        let mut world = Self::seed(db).await;
        world.sqlite_dir = Some(dir);
        world
    }

    /// `None` (with a skip line) when no Postgres is reachable and CI's
    /// requirement is not set.
    pub async fn postgres(test: &str) -> Option<Self> {
        match kyomi_core::test_db::connect_test_pool().await {
            Ok(db) if db.is_postgres() => Some(Self::seed(db).await),
            other => {
                assert!(
                    kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_REQUIRE_POSTGRES_TESTS"))
                        .as_deref()
                        != Ok("1"),
                    "{test}: Postgres is required but unavailable ({:?})",
                    other.err()
                );
                eprintln!("SKIP: {test} — Postgres unavailable");
                None
            }
        }
    }

    async fn seed(db: DbPool) -> Self {
        let _ = kyomi_core::constants::load_with_fallback();
        let (ws, other_ws) = (unique("ws"), unique("ws"));
        let (admin, a, b, outsider) = (unique("adm"), unique("a"), unique("b"), unique("out"));
        for user in [&admin, &a, &b, &outsider] {
            db_execute!(
                db,
                "INSERT INTO users (user_id, email, name, active) VALUES ($1, $2, $3, TRUE)",
                user,
                format!("{user}@test.local"),
                user
            )
            .expect("insert user");
        }
        for (workspace, owner) in [(&ws, &admin), (&other_ws, &outsider)] {
            db_execute!(
                db,
                "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ($1, $2, $3)",
                workspace,
                workspace,
                owner
            )
            .expect("insert workspace");
        }
        for (workspace, user, role) in [
            (&ws, &admin, "workspace_admin"),
            (&ws, &a, "workspace_user"),
            (&ws, &b, "workspace_user"),
            (&other_ws, &outsider, "workspace_admin"),
        ] {
            db_execute!(
                db,
                "INSERT INTO workspace_users (workspace_id, user_id, role, active) VALUES ($1, $2, $3, TRUE)",
                workspace,
                user,
                role
            )
            .expect("insert membership");
        }
        let server = Arc::new(FakeMcp::default());
        server.set_tools(vec![list_issues_tool()]);
        Self {
            admin: auth_user(&admin, &ws, WorkspaceRole::WorkspaceAdmin),
            a: auth_user(&a, &ws, WorkspaceRole::WorkspaceUser),
            b: auth_user(&b, &ws, WorkspaceRole::WorkspaceUser),
            outsider: auth_user(&outsider, &other_ws, WorkspaceRole::WorkspaceAdmin),
            authorizer: Arc::new(McpAuthorizer::new(server.clone())),
            server,
            db,
            ws,
            other_ws,
            sqlite_dir: None,
        }
    }

    /// A connection of `ws` made by its admin, with no credential yet.
    pub async fn connection(&self, name: &str, mode: McpCredentialMode) -> McpConnection {
        self.create(&self.admin, name, mode).await
    }

    /// A connection of `other_ws`, which `ws` must not see.
    pub async fn connection_in_other_workspace(
        &self,
        name: &str,
        mode: McpCredentialMode,
    ) -> McpConnection {
        self.create(&self.outsider, name, mode).await
    }

    async fn create(&self, admin: &AuthUser, name: &str, mode: McpCredentialMode) -> McpConnection {
        create_connection(
            &self.db,
            admin,
            Deployment::KyomiCloud,
            NewMcpConnection {
                name: name.into(),
                slug: None,
                endpoint: ENDPOINT.into(),
                auth_kind: McpAuthKind::Bearer,
                credential_mode: mode,
            },
        )
        .await
        .expect("create connection")
    }

    pub async fn shared_token(&self, connection: &McpConnection, token: &str) {
        set_shared_token(&self.db, &self.admin, &connection.connection_id, ENDPOINT, token, &KEY)
            .await
            .expect("shared token");
    }

    pub async fn own_token(&self, connection: &McpConnection, user: &AuthUser, token: &str) {
        set_own_token(&self.db, user, &connection.connection_id, ENDPOINT, token, &KEY)
            .await
            .expect("own token");
    }

    /// A database datasource `warehouse` of `ws`, on the test Postgres server,
    /// for charts that read a database beside an MCP connection.
    pub async fn warehouse(&self) {
        let url = url::Url::parse(&kyomi_core::test_db::test_database_url()).expect("test URL");
        create_datasource(
            &self.db,
            CreateDatasourceParams {
                workspace_id: &self.ws,
                name: "warehouse",
                slug: Some("warehouse"),
                ds_type: "postgres",
                connection_config: json!({
                    "host": url.host_str(),
                    "port": url.port(),
                    "database": "postgres",
                    "ssl_mode": "disable",
                    "shared_credentials": true,
                    "shared_username": url.username(),
                    "shared_password": url.password(),
                }),
                connection_type: Some("direct"),
                encryption_key: &KEY,
                deployment: Deployment::SelfHosted,
            },
        )
        .await
        .expect("create datasource");
    }

    /// Remove what this world added: its SQLite file, or its rows in the shared
    /// Postgres test database.
    pub async fn cleanup(&self) {
        if let Some(dir) = &self.sqlite_dir {
            std::fs::remove_dir_all(dir).expect("remove temp dir");
            return;
        }
        for ws in [&self.ws, &self.other_ws] {
            db_execute!(
                self.db,
                "DELETE FROM chat_messages WHERE session_id IN (SELECT session_id FROM chat_sessions WHERE workspace_id = $1)",
                ws
            )
            .expect("delete messages");
            db_execute!(self.db, "DELETE FROM chat_sessions WHERE workspace_id = $1", ws)
                .expect("delete sessions");
            db_execute!(self.db, "DELETE FROM api_usage_log WHERE workspace_id = $1", ws)
                .expect("delete usage");
            db_execute!(self.db, "DELETE FROM dashboards WHERE workspace_id = $1", ws)
                .expect("delete dashboards");
            db_execute!(self.db, "DELETE FROM datasource_configs WHERE workspace_id = $1", ws)
                .expect("delete datasources");
            db_execute!(self.db, "DELETE FROM workspace_users WHERE workspace_id = $1", ws)
                .expect("delete members");
            db_execute!(self.db, "DELETE FROM workspaces WHERE workspace_id = $1", ws)
                .expect("delete workspace");
        }
        for user in [&self.admin, &self.a, &self.b, &self.outsider] {
            db_execute!(self.db, "DELETE FROM users WHERE user_id = $1", &user.user_id)
                .expect("delete user");
        }
    }
}
