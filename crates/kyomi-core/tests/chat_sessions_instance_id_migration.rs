// SPDX-License-Identifier: AGPL-3.0-or-later

//! Regression tests for the `chat_sessions.session_instance_id` migrations:
//! `apps/server/migrations-sqlite/00062_chat_sessions_instance_id.sql` and
//! `apps/server/migrations/20261220000000_chat_sessions_instance_id.sql`.
//!
//! Both migrations backfill existing rows and must leave every existing/new
//! row with its own non-empty opaque token. SQLite also relies on the AFTER
//! INSERT trigger for raw inserts that omit the column. These tests run the
//! real migration SQL against seeded pre-migration rows (SQLite through the
//! real migrator restricted to version N-1/N; Postgres via the real file on a
//! transaction-local shadow table) and assert non-empty, unique values plus
//! the trigger/default behavior.

use std::borrow::Cow;
use std::path::Path;

use sqlx::migrate::Migrator;
use sqlx::sqlite::SqlitePoolOptions;

const TARGET_MIGRATION_VERSION: i64 = 62;
const POSTGRES_SQL: &str =
    include_str!("../../../apps/server/migrations/20261220000000_chat_sessions_instance_id.sql");

async fn sqlite_migrator_up_to(version_limit: i64) -> Migrator {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../apps/server/migrations-sqlite"
    );
    let full = Migrator::new(Path::new(dir))
        .await
        .expect("resolve apps/server/migrations-sqlite at runtime");
    let restricted: Vec<_> = full
        .migrations
        .iter()
        .filter(|migration| migration.version <= version_limit)
        .cloned()
        .collect();
    assert!(
        !restricted.is_empty(),
        "version_limit {version_limit} excluded every migration"
    );
    Migrator {
        migrations: Cow::Owned(restricted),
        ..full
    }
}

fn assert_token(label: &str, token: &str) {
    assert_eq!(
        token.len(),
        32,
        "{label}: expected 32-char opaque token, got {token:?}"
    );
    assert!(
        token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "{label}: expected lowercase hex token, got {token:?}"
    );
}

fn assert_distinct(label_a: &str, token_a: &str, label_b: &str, token_b: &str) {
    assert_token(label_a, token_a);
    assert_token(label_b, token_b);
    assert_ne!(
        token_a, token_b,
        "{label_a} and {label_b} must not share a backfilled/default token"
    );
}

#[tokio::test]
async fn migration_00062_backfills_legacy_rows_and_triggers_raw_inserts() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");

    sqlite_migrator_up_to(TARGET_MIGRATION_VERSION - 1)
        .await
        .run(&pool)
        .await
        .expect("run migrations up to 00061");

    sqlx::query(
        "INSERT INTO users (user_id, email) VALUES ('user-a', 'a@example.com')",
    )
    .execute(&pool)
    .await
    .expect("seed user");
    sqlx::query(
        "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
         VALUES ('ws-1', 'WS1', 'user-a')",
    )
    .execute(&pool)
    .await
    .expect("seed workspace");

    // Seed two existing rows before the column exists.
    for session_id in ["legacy-a", "legacy-b"] {
        sqlx::query(
            "INSERT INTO chat_sessions (session_id, user_id, workspace_id) \
             VALUES ($1, 'user-a', 'ws-1')",
        )
        .bind(session_id)
        .execute(&pool)
        .await
        .expect("seed legacy chat session");
    }

    sqlite_migrator_up_to(TARGET_MIGRATION_VERSION)
        .await
        .run(&pool)
        .await
        .expect("run migration 00062");

    let legacy_a: String =
        sqlx::query_scalar("SELECT session_instance_id FROM chat_sessions WHERE session_id = 'legacy-a'")
            .fetch_one(&pool)
            .await
            .expect("fetch legacy-a token");
    let legacy_b: String =
        sqlx::query_scalar("SELECT session_instance_id FROM chat_sessions WHERE session_id = 'legacy-b'")
            .fetch_one(&pool)
            .await
            .expect("fetch legacy-b token");
    assert_distinct("legacy-a", &legacy_a, "legacy-b", &legacy_b);

    // Raw inserts omitting the column get their own token through the trigger.
    sqlx::query(
        "INSERT INTO chat_sessions (session_id, user_id, workspace_id) \
         VALUES ('raw-omitted', 'user-a', 'ws-1')",
    )
    .execute(&pool)
    .await
    .expect("raw insert omitting session_instance_id");
    let raw_omitted: String =
        sqlx::query_scalar("SELECT session_instance_id FROM chat_sessions WHERE session_id = 'raw-omitted'")
            .fetch_one(&pool)
            .await
            .expect("fetch raw-omitted token");
    assert_distinct("legacy-a", &legacy_a, "raw-omitted", &raw_omitted);

    // An explicit non-empty token is left untouched (the trigger only fills '').
    sqlx::query(
        "INSERT INTO chat_sessions (session_id, user_id, workspace_id, session_instance_id) \
         VALUES ('explicit', 'user-a', 'ws-1', 'fixed-explicit-token')",
    )
    .execute(&pool)
    .await
    .expect("raw insert with explicit token");
    let explicit: String =
        sqlx::query_scalar("SELECT session_instance_id FROM chat_sessions WHERE session_id = 'explicit'")
            .fetch_one(&pool)
            .await
            .expect("fetch explicit token");
    assert_eq!(explicit, "fixed-explicit-token");
}

#[tokio::test]
async fn migration_chat_sessions_instance_id_backfills_postgres_existing_rows() {
    let db = match kyomi_core::test_db::connect_test_pool().await {
        Ok(db) => db,
        Err(error) => {
            assert_ne!(
                kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_REQUIRE_POSTGRES_TESTS"))
                    .as_deref(),
                Ok("1"),
                "required Postgres unavailable: {error}"
            );
            eprintln!(
                "SKIP: migration_chat_sessions_instance_id_postgres — Postgres unavailable: {error}"
            );
            return;
        }
    };
    let kyomi_core::DbPool::Postgres(pool) = db else {
        panic!("Postgres required");
    };
    let mut tx = pool.begin().await.expect("begin transaction");
    sqlx::query("CREATE TEMP TABLE chat_sessions (session_id TEXT PRIMARY KEY) ON COMMIT DROP")
        .execute(&mut *tx)
        .await
        .expect("create temp chat_sessions");
    for session_id in ["legacy-a", "legacy-b"] {
        sqlx::query("INSERT INTO chat_sessions (session_id) VALUES ($1)")
            .bind(session_id)
            .execute(&mut *tx)
            .await
            .expect("seed legacy chat session");
    }

    sqlx::raw_sql(POSTGRES_SQL)
        .execute(&mut *tx)
        .await
        .expect("run real Postgres migration SQL against shadow table");

    let legacy_a: String =
        sqlx::query_scalar("SELECT session_instance_id FROM chat_sessions WHERE session_id = 'legacy-a'")
            .fetch_one(&mut *tx)
            .await
            .expect("fetch legacy-a token");
    let legacy_b: String =
        sqlx::query_scalar("SELECT session_instance_id FROM chat_sessions WHERE session_id = 'legacy-b'")
            .fetch_one(&mut *tx)
            .await
            .expect("fetch legacy-b token");
    assert_distinct("legacy-a", &legacy_a, "legacy-b", &legacy_b);

    // Inserts after the migration that omit the column use the volatile default.
    sqlx::query("INSERT INTO chat_sessions (session_id) VALUES ('raw-omitted')")
        .execute(&mut *tx)
        .await
        .expect("raw insert omitting session_instance_id");
    let raw_omitted: String =
        sqlx::query_scalar("SELECT session_instance_id FROM chat_sessions WHERE session_id = 'raw-omitted'")
            .fetch_one(&mut *tx)
            .await
            .expect("fetch raw-omitted token");
    assert_distinct("legacy-a", &legacy_a, "raw-omitted", &raw_omitted);
    tx.commit().await.expect("commit transaction");
}
