// SPDX-License-Identifier: AGPL-3.0-or-later

//! Real-Postgres proof for KYO-1064: a schema with more than 1,000 tables and
//! a table with more than 1,000 columns must be listed in full end to end
//! through the real Postgres provider and indexer. Skipped when no Postgres is
//! reachable (required in CI via `KYOMI_REQUIRE_POSTGRES_TESTS=1`).

use kyomi_core::DbPool;
use kyomi_datasource_server::DatasourceProvider;

use super::PostgresIndexer;
use crate::catalog::traits::SQLCatalogIndexer;

fn pg(db: &DbPool) -> &sqlx::PgPool {
    match db {
        DbPool::Postgres(pool) => pool,
        DbPool::Sqlite(_) => panic!("expected a Postgres test pool"),
    }
}

fn require_postgres() -> bool {
    kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_REQUIRE_POSTGRES_TESTS"))
        .as_deref()
        == Ok("1")
}

async fn isolated_postgres_or_skip(name: &str) -> Option<kyomi_core::test_db::IsolatedTestDatabase> {
    match kyomi_core::test_db::IsolatedTestDatabase::create().await {
        Ok(db) => Some(db),
        Err(e) => {
            if require_postgres() {
                panic!("{name}: KYOMI_REQUIRE_POSTGRES_TESTS=1 but Postgres is unavailable ({e})");
            }
            eprintln!("SKIP: {name} — Postgres unavailable");
            None
        }
    }
}

fn connection_config_for_test_url(database: &str) -> serde_json::Value {
    let url = kyomi_core::test_db::test_database_url();
    let parsed = url::Url::parse(&url).expect("valid Postgres test database URL");
    let host = parsed.host_str().expect("test database URL has a host");
    let port = parsed.port().unwrap_or(5432);
    serde_json::json!({
        "host": host,
        "port": port,
        "database": database,
        "ssl_mode": "disable",
    })
}

fn credentials_for_test_url() -> serde_json::Value {
    let url = kyomi_core::test_db::test_database_url();
    let parsed = url::Url::parse(&url).expect("valid Postgres test database URL");
    serde_json::json!({
        "username": parsed.username(),
        "password": parsed.password().unwrap_or(""),
    })
}

/// 1,199 ordinary tables plus one 1,200-column table = more than 1,000
/// tables, one of them wider than 1,000 columns.
async fn create_large_schema(pool: &sqlx::PgPool, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(r#"CREATE SCHEMA "{schema}""#)))
        .execute(pool)
        .await
        .expect("create test schema");

    let mut tx = pool.begin().await.expect("begin DDL transaction");
    for i in 0..1199 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"CREATE TABLE "{schema}"."table_{i:04}" (id integer)"#
        )))
        .execute(&mut *tx)
        .await
        .expect("create ordinary test table");
    }
    let columns = (0..1200)
        .map(|i| format!(r#""column_{i:04}" integer"#))
        .collect::<Vec<_>>()
        .join(", ");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"CREATE TABLE "{schema}"."wide_table" ({columns})"#
    )))
    .execute(&mut *tx)
    .await
    .expect("create 1200-column test table");
    tx.commit().await.expect("commit DDL transaction");
}

#[tokio::test]
async fn postgres_indexer_lists_more_than_1000_tables_and_columns() {
    let Some(isolated) = isolated_postgres_or_skip("postgres_indexer_lists_more_than_1000_tables_and_columns").await else {
        return;
    };

    let schema = format!(
        "kyo1064_large_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    create_large_schema(pg(&isolated.pool), &schema).await;

    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pg(&isolated.pool))
        .await
        .expect("read current database name");
    let connection_config = connection_config_for_test_url(&database);
    let credentials = credentials_for_test_url();

    let indexer = PostgresIndexer;
    let provider = match indexer
        .create_provider(
            &connection_config,
            &credentials,
            kyomi_core::datasource_registry::Deployment::SelfHosted,
            None,
        )
        .await
    {
        Ok(provider) => provider,
        Err(e) => {
            let _ = isolated.drop_database().await;
            panic!("create Postgres provider: {e}");
        }
    };

    let tables = indexer
        .get_tables_in_container(provider.as_ref(), &schema, None)
        .await;
    let columns = indexer
        .get_table_columns(provider.as_ref(), &schema, "wide_table")
        .await;

    provider.close().await;
    let dropped = isolated.drop_database().await;

    let tables = tables.expect("listing tables must succeed");
    let columns = columns.expect("listing columns must succeed");
    dropped.expect("drop isolated test database");

    assert_eq!(
        tables.len(),
        1200,
        "all 1,200 tables must be listed, not just the first 1,000"
    );
    assert!(
        tables.iter().any(|table| table.name == "table_0000"),
        "the first table must be listed"
    );
    assert!(
        tables.iter().any(|table| table.name == "table_1198"),
        "the 1,199th ordinary table must be listed"
    );
    assert!(
        tables.iter().any(|table| table.name == "wide_table"),
        "the 1,200th table (the wide table) must be listed"
    );

    assert_eq!(
        columns.len(),
        1200,
        "all 1,200 columns of the wide table must be listed, not just the first 1,000"
    );
    assert_eq!(
        columns.first().map(|column| column.name.as_str()),
        Some("column_0000"),
        "the first column must be listed in ordinal order"
    );
    assert_eq!(
        columns.last().map(|column| column.name.as_str()),
        Some("column_1199"),
        "the 1,200th column must be listed, not cut off at 1,000"
    );
}
