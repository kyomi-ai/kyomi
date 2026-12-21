// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1041: the October personal-MCP privacy layer and per-tool grants are
//! removed by forward migrations. Rows that carried the old markers keep
//! behaving like ordinary rows: a marked chat can be shared and a marked
//! dashboard can be added to a collection.

#[path = "common/postgres_test_pool.rs"]
mod postgres_test_pool;
#[path = "common/sqlite_migrator.rs"]
mod sqlite_migrator;

use sqlite_migrator::{migrator_up_to, sqlite_migrator_up_to};

const SQLITE_PRE_MIGRATION_VERSION: i64 = 63;
const POSTGRES_PRE_MIGRATION_VERSION: i64 = 20261221000000;
const POSTGRES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/server/migrations");

const REMOVED_TABLES: &[&str] = &[
    "personal_mcp_private_documents",
    "personal_mcp_private_contexts",
    "user_mcp_tool_grants",
    "user_mcp_tool_catalogs",
];

const REMOVED_TRIGGERS: &[&str] = &[
    "personal_mcp_private_session",
    "personal_mcp_private_session_insert",
    "personal_mcp_session_immutable",
    "personal_mcp_collection_add",
    "personal_mcp_collection_move",
    "personal_mcp_collection_share",
    "personal_mcp_document_owner",
];

async fn assert_sqlite_schema_clean(pool: &sqlx::SqlitePool) {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('chat_sessions')")
            .fetch_all(pool)
            .await
            .expect("read chat_sessions columns");
    for removed in ["personal_data_owner_id", "personal_data_document_id"] {
        assert!(
            !columns.iter().any(|column| column == removed),
            "chat_sessions still has removed column {removed}: {columns:?}"
        );
    }

    let objects: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type IN ('table','trigger')")
            .fetch_all(pool)
            .await
            .expect("read sqlite schema objects");
    for removed in REMOVED_TABLES.iter().chain(REMOVED_TRIGGERS.iter()) {
        assert!(
            !objects.iter().any(|name| name == removed),
            "SQLite schema still has removed object {removed}: {objects:?}"
        );
    }
}

async fn assert_sqlite_ordinary_rows_work(pool: &sqlx::SqlitePool) {
    let shared = sqlx::query("UPDATE chat_sessions SET shared = 1 WHERE session_id = 'marked-chat'")
        .execute(pool)
        .await
        .expect("share the previously marked chat")
        .rows_affected();
    assert_eq!(shared, 1, "the marked chat must be shareable");

    sqlx::query(
        "INSERT INTO collections (id, workspace_id, name, created_by) \
         VALUES ('coll-1', 'ws-1', 'Collection', 'user-a')",
    )
    .execute(pool)
    .await
    .expect("seed collection");
    let added = sqlx::query(
        "INSERT INTO collection_dashboards (collection_id, dashboard_id) \
         VALUES ('coll-1', 'marked-dashboard')",
    )
    .execute(pool)
    .await
    .expect("add the previously marked dashboard to a collection")
    .rows_affected();
    assert_eq!(added, 1, "the marked dashboard must be addable to a collection");
}

#[tokio::test]
async fn migration_00064_removes_personal_mcp_privacy_and_grants_sqlite() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .expect("enable foreign keys");
    sqlite_migrator_up_to(SQLITE_PRE_MIGRATION_VERSION)
        .await
        .run(&pool)
        .await
        .expect("run migrations up to 00063");

    for user in ["user-a", "user-b"] {
        sqlx::query("INSERT INTO users (user_id, email) VALUES ($1, $2)")
            .bind(user)
            .bind(format!("{user}@example.com"))
            .execute(&pool)
            .await
            .expect("seed user");
    }
    sqlx::query(
        "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
         VALUES ('ws-1', 'WS1', 'user-a')",
    )
    .execute(&pool)
    .await
    .expect("seed workspace");
    for user in ["user-a", "user-b"] {
        sqlx::query(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
             VALUES ('ws-1', $1, 'workspace_admin', TRUE)",
        )
        .bind(user)
        .execute(&pool)
        .await
        .expect("seed membership");
    }
    sqlx::query(
        "INSERT INTO chat_sessions \
         (session_id, user_id, workspace_id, shared, personal_data_owner_id, personal_data_document_id) \
         VALUES ('marked-chat', 'user-a', 'ws-1', FALSE, 'user-a', NULL)",
    )
    .execute(&pool)
    .await
    .expect("seed a chat row carrying the privacy marker");
    sqlx::query(
        "INSERT INTO dashboards (dashboard_id, user_id, workspace_id, title) \
         VALUES ('marked-dashboard', 'user-a', 'ws-1', 'Marked dashboard')",
    )
    .execute(&pool)
    .await
    .expect("seed dashboard");
    sqlx::query(
        "INSERT INTO personal_mcp_private_documents (dashboard_id, owner_user_id) \
         VALUES ('marked-dashboard', 'user-a')",
    )
    .execute(&pool)
    .await
    .expect("mark the dashboard private");
    sqlx::query(
        "INSERT INTO personal_mcp_private_contexts (owner_user_id, workspace_id) \
         VALUES ('user-a', 'ws-1')",
    )
    .execute(&pool)
    .await
    .expect("seed private context");

    sqlite_migrator_up_to(i64::MAX)
        .await
        .run(&pool)
        .await
        .expect("run the removal migration");
    assert_sqlite_schema_clean(&pool).await;
    assert_sqlite_ordinary_rows_work(&pool).await;
}

struct PostgresChecks {
    removed_columns: Vec<(&'static str, i64)>,
    removed_tables: Vec<(&'static str, i64)>,
    removed_triggers: Vec<(&'static str, i64)>,
    removed_functions: Vec<(&'static str, i64)>,
    privacy_constraint: i64,
    shared_rows: u64,
    added_rows: u64,
}

async fn run_postgres_removal(
    pool: &sqlx::PgPool,
    pre: &sqlx::migrate::Migrator,
    full: &sqlx::migrate::Migrator,
) -> Result<PostgresChecks, String> {
    pre.run(pool)
        .await
        .map_err(|e| format!("run Postgres migrations up to 20261221000000: {e}"))?;

    for user in ["user-a", "user-b"] {
        sqlx::query("INSERT INTO users (user_id, email) VALUES ($1, $2)")
            .bind(user)
            .bind(format!("{user}@example.com"))
            .execute(pool)
            .await
            .map_err(|e| format!("seed user {user}: {e}"))?;
    }
    sqlx::query(
        "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
         VALUES ('ws-1', 'WS1', 'user-a')",
    )
    .execute(pool)
    .await
    .map_err(|e| format!("seed workspace: {e}"))?;
    for user in ["user-a", "user-b"] {
        sqlx::query(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
             VALUES ('ws-1', $1, 'workspace_admin', TRUE)",
        )
        .bind(user)
        .execute(pool)
        .await
        .map_err(|e| format!("seed membership {user}: {e}"))?;
    }
    sqlx::query(
        "INSERT INTO chat_sessions \
         (session_id, user_id, workspace_id, shared, personal_data_owner_id, personal_data_document_id) \
         VALUES ('marked-chat', 'user-a', 'ws-1', FALSE, 'user-a', NULL)",
    )
    .execute(pool)
    .await
    .map_err(|e| format!("seed a chat row carrying the privacy marker: {e}"))?;
    sqlx::query(
        "INSERT INTO dashboards (dashboard_id, user_id, workspace_id, title) \
         VALUES ('marked-dashboard', 'user-a', 'ws-1', 'Marked dashboard')",
    )
    .execute(pool)
    .await
    .map_err(|e| format!("seed dashboard: {e}"))?;
    sqlx::query(
        "INSERT INTO personal_mcp_private_documents (dashboard_id, owner_user_id) \
         VALUES ('marked-dashboard', 'user-a')",
    )
    .execute(pool)
    .await
    .map_err(|e| format!("mark the dashboard private: {e}"))?;
    sqlx::query(
        "INSERT INTO personal_mcp_private_contexts (owner_user_id, workspace_id) \
         VALUES ('user-a', 'ws-1')",
    )
    .execute(pool)
    .await
    .map_err(|e| format!("seed private context: {e}"))?;

    full.run(pool)
        .await
        .map_err(|e| format!("run the removal migration: {e}"))?;

    let mut removed_columns = Vec::new();
    for removed in ["personal_data_owner_id", "personal_data_document_id"] {
        let present: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'chat_sessions' AND column_name = $1",
        )
        .bind(removed)
        .fetch_one(pool)
        .await
        .map_err(|e| format!("read column {removed}: {e}"))?;
        removed_columns.push((removed, present));
    }
    let mut removed_tables = Vec::new();
    for removed in REMOVED_TABLES {
        let present: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name = $1",
        )
        .bind(removed)
        .fetch_one(pool)
        .await
        .map_err(|e| format!("read table {removed}: {e}"))?;
        removed_tables.push((*removed, present));
    }
    let mut removed_triggers = Vec::new();
    for removed in REMOVED_TRIGGERS {
        let present: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'public' AND t.tgname = $1 AND NOT t.tgisinternal",
        )
        .bind(removed)
        .fetch_one(pool)
        .await
        .map_err(|e| format!("read trigger {removed}: {e}"))?;
        removed_triggers.push((*removed, present));
    }
    let mut removed_functions = Vec::new();
    for removed in ["personal_mcp_collection_privacy", "personal_mcp_immutable_privacy"] {
        let present: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = 'public' AND p.proname = $1",
        )
        .bind(removed)
        .fetch_one(pool)
        .await
        .map_err(|e| format!("read function {removed}: {e}"))?;
        removed_functions.push((removed, present));
    }
    let privacy_constraint: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_constraint WHERE conname = 'personal_mcp_private_session'",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| format!("read constraints: {e}"))?;

    let shared_rows = sqlx::query("UPDATE chat_sessions SET shared = TRUE WHERE session_id = 'marked-chat'")
        .execute(pool)
        .await
        .map_err(|e| format!("share the previously marked chat: {e}"))?
        .rows_affected();
    sqlx::query(
        "INSERT INTO collections (id, workspace_id, name, created_by) \
         VALUES ('coll-1', 'ws-1', 'Collection', 'user-a')",
    )
    .execute(pool)
    .await
    .map_err(|e| format!("seed collection: {e}"))?;
    let added_rows = sqlx::query(
        "INSERT INTO collection_dashboards (collection_id, dashboard_id) \
         VALUES ('coll-1', 'marked-dashboard')",
    )
    .execute(pool)
    .await
    .map_err(|e| format!("add the previously marked dashboard to a collection: {e}"))?
    .rows_affected();

    Ok(PostgresChecks {
        removed_columns,
        removed_tables,
        removed_triggers,
        removed_functions,
        privacy_constraint,
        shared_rows,
        added_rows,
    })
}

#[tokio::test]
async fn migration_20261222000000_removes_personal_mcp_privacy_and_grants_postgres() {
    let pre = migrator_up_to(POSTGRES_DIR, POSTGRES_PRE_MIGRATION_VERSION).await;
    let full = migrator_up_to(POSTGRES_DIR, i64::MAX).await;
    let Some(seed_pool) =
        crate::postgres_test_pool::postgres_test_pool_or_skip("personal_mcp_removal_migration_postgres")
            .await
    else {
        return;
    };
    seed_pool.close().await;

    let base_url = kyomi_core::test_db::test_database_url();
    let (server_url, _) = kyomi_core::test_db::split_database_url(&base_url);
    let admin_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{server_url}/postgres"))
        .await
        .expect("connect Postgres admin database");
    let scratch_db = format!("kyomi_kyo1041_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{scratch_db}\"")))
        .execute(&admin_pool)
        .await
        .expect("create scratch database");
    let scratch_url = format!("{server_url}/{scratch_db}");
    let pool = sqlx::PgPool::connect(&scratch_url)
        .await
        .expect("connect scratch database");

    let outcome = run_postgres_removal(&pool, &pre, &full).await;
    pool.close().await;
    let dropped = kyomi_core::test_db::drop_test_database(&admin_pool, &scratch_db).await;
    admin_pool.close().await;
    dropped.expect("drop scratch database");
    let checks = outcome.expect("Postgres removal migration verification");

    for (removed, present) in checks.removed_columns {
        assert_eq!(present, 0, "chat_sessions still has removed column {removed}");
    }
    for (removed, present) in checks.removed_tables {
        assert_eq!(present, 0, "Postgres still has removed table {removed}");
    }
    for (removed, present) in checks.removed_triggers {
        assert_eq!(present, 0, "Postgres still has removed trigger {removed}");
    }
    for (removed, present) in checks.removed_functions {
        assert_eq!(present, 0, "Postgres still has removed function {removed}");
    }
    assert_eq!(
        checks.privacy_constraint, 0,
        "Postgres still has the removed privacy check"
    );
    assert_eq!(checks.shared_rows, 1, "the marked chat must be shareable");
    assert_eq!(
        checks.added_rows, 1,
        "the marked dashboard must be addable to a collection"
    );
}
