// SPDX-License-Identifier: AGPL-3.0-or-later

//! Real-Postgres proof for KYO-1064: a schema with more than 1,000 tables and
//! a table with more than 1,000 columns must be listed in full end to end
//! through the real Postgres provider and indexer, and cached in full.
//! Skipped when no Postgres is reachable (required in CI via
//! `KYOMI_REQUIRE_POSTGRES_TESTS=1`).

use std::sync::Arc;

use kyomi_auth::catalog::helpers::IndexerContext;
use kyomi_core::DbPool;
use kyomi_embed::EmbeddingService;
use pgvector::Vector;
use serde_json::json;

use super::PostgresIndexer;
use crate::catalog::traits::{CatalogIndexer, SQLCatalogIndexer};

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
    json!({
        "host": host,
        "port": port,
        "database": database,
        "ssl_mode": "disable",
    })
}

fn credentials_for_test_url() -> serde_json::Value {
    let url = kyomi_core::test_db::test_database_url();
    let parsed = url::Url::parse(&url).expect("valid Postgres test database URL");
    json!({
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

/// Seed the catalog rows and one stored embedding per table, matching the
/// exact schema signatures the Postgres indexer will read back. Caching a
/// table whose schema is unchanged and whose embedding exists only touches
/// `last_verified`, so this proves the full 1,200-table/1,200-column read
/// without spending minutes running the embedding model over 3,600 texts.
async fn seed_matching_catalog_rows(
    pool: &sqlx::PgPool,
    workspace_id: &str,
    datasource_config_id: &str,
    database: &str,
    schema: &str,
) {
    sqlx::query("INSERT INTO users (user_id, email) VALUES ($1, $2)")
        .bind("user-1064")
        .bind("user-1064@test.local")
        .execute(pool)
        .await
        .expect("insert user");
    sqlx::query(
        "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ($1, 'WS', $2)",
    )
    .bind(workspace_id)
    .bind("user-1064")
    .execute(pool)
    .await
    .expect("insert workspace");
    sqlx::query(
        "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
         VALUES ($1, $2, 'PG', 'postgres', 'pg-large')",
    )
    .bind(datasource_config_id)
    .bind(workspace_id)
    .execute(pool)
    .await
    .expect("insert datasource config");

    let wide_columns: Vec<serde_json::Value> = (0..1200)
        .map(|i| {
            json!({
                "name": format!("column_{i:04}"),
                "type": "integer",
                "native_type": "integer",
                "description": "",
            })
        })
        .collect();

    let mut tx = pool.begin().await.expect("begin seed transaction");
    for i in 0..1199 {
        let table_name = format!("table_{i:04}");
        let metadata = json!({
            "table_name": table_name,
            "dataset_id": schema,
            "project_id": database,
            "table_type": "BASE TABLE",
            "columns": [{
                "name": "id",
                "type": "integer",
                "native_type": "integer",
                "description": "",
            }],
        });
        insert_cached_table(
            &mut tx,
            workspace_id,
            datasource_config_id,
            database,
            schema,
            &table_name,
            &metadata,
        )
        .await;
    }
    let wide_metadata = json!({
        "table_name": "wide_table",
        "dataset_id": schema,
        "project_id": database,
        "table_type": "BASE TABLE",
        "columns": wide_columns,
    });
    insert_cached_table(
        &mut tx,
        workspace_id,
        datasource_config_id,
        database,
        schema,
        "wide_table",
        &wide_metadata,
    )
    .await;
    tx.commit().await.expect("commit seed transaction");
}

async fn insert_cached_table(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workspace_id: &str,
    datasource_config_id: &str,
    database: &str,
    schema: &str,
    table_name: &str,
    metadata: &serde_json::Value,
) {
    let cache_id: i32 = sqlx::query_scalar(
        "INSERT INTO datasource_table_cache \
            (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived) \
         VALUES ($1, $2, $3, $4, $5, $6, false) RETURNING id",
    )
    .bind(workspace_id)
    .bind(datasource_config_id)
    .bind(database)
    .bind(schema)
    .bind(table_name)
    .bind(metadata)
    .fetch_one(&mut **tx)
    .await
    .expect("insert cached table");

    sqlx::query(
        "INSERT INTO datasource_search_embeddings \
            (table_cache_id, workspace_id, project_id, dataset_id, table_id, entry_type, text, weight, embedding, datasource_config_id) \
         VALUES ($1, $2, $3, $4, $5, 'schema_table', $6, 1.0, $7, $8)",
    )
    .bind(cache_id)
    .bind(workspace_id)
    .bind(database)
    .bind(schema)
    .bind(table_name)
    .bind(format!("{schema}.{table_name}"))
    .bind(Vector::from(vec![0.0f32; 384]))
    .bind(datasource_config_id)
    .execute(&mut **tx)
    .await
    .expect("insert cached table embedding");
}

#[tokio::test]
async fn postgres_indexer_lists_and_indexes_more_than_1000_tables_and_columns() {
    let Some(isolated) = isolated_postgres_or_skip(
        "postgres_indexer_lists_and_indexes_more_than_1000_tables_and_columns",
    )
    .await
    else {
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
    let workspace_id = "ws-kyo1064";
    let datasource_config_id = "ds-kyo1064";
    seed_matching_catalog_rows(
        pg(&isolated.pool),
        workspace_id,
        datasource_config_id,
        &database,
        &schema,
    )
    .await;

    let mut connection_config = connection_config_for_test_url(&database);
    connection_config
        .as_object_mut()
        .expect("object config")
        .insert(
            "catalog_schemas".to_string(),
            json!([schema.clone()]),
        );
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

    let ctx = IndexerContext {
        connection_type: "direct".to_string(),
        workspace_id: workspace_id.to_string(),
        datasource_config_id: datasource_config_id.to_string(),
        connection_config,
        encryption_key: Arc::new([0u8; 32]),
        deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
        managed_datasource: None,
    };
    let embedding = EmbeddingService::new().expect("load embedding model");
    let index_result = indexer
        .index_catalog(
            &ctx,
            &isolated.pool,
            &embedding,
            None,
            Some(&credentials),
            None,
        )
        .await;
    let live_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM datasource_table_cache \
         WHERE workspace_id = $1 AND datasource_config_id = $2 AND is_archived = false",
    )
    .bind(workspace_id)
    .bind(datasource_config_id)
    .fetch_one(pg(&isolated.pool))
    .await
    .expect("count live cached tables");
    let wide_metadata: serde_json::Value = sqlx::query_scalar(
        "SELECT table_metadata FROM datasource_table_cache \
         WHERE workspace_id = $1 AND datasource_config_id = $2 AND table_id = 'wide_table'",
    )
    .bind(workspace_id)
    .bind(datasource_config_id)
    .fetch_one(pg(&isolated.pool))
    .await
    .expect("read wide table metadata");
    let persisted_status: String = sqlx::query_scalar(
        "SELECT catalog_refresh_status FROM datasource_configs WHERE id = $1",
    )
    .bind(datasource_config_id)
    .fetch_one(pg(&isolated.pool))
    .await
    .expect("read datasource status");

    let dropped = isolated.drop_database().await;
    dropped.expect("drop isolated test database");

    let tables = tables.expect("listing tables must succeed");
    let columns = columns.expect("listing columns must succeed");
    assert_eq!(
        tables.len(),
        1200,
        "all 1,200 tables must be listed, not just the first 1,000"
    );
    assert!(tables.iter().any(|table| table.name == "table_0000"));
    assert!(tables.iter().any(|table| table.name == "table_1198"));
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
        Some("column_0000")
    );
    assert_eq!(
        columns.last().map(|column| column.name.as_str()),
        Some("column_1199"),
        "the 1,200th column must be listed, not cut off at 1,000"
    );

    assert_eq!(
        index_result.status, "completed",
        "a complete run reports completed: {index_result:?}"
    );
    assert_eq!(
        index_result.tables_indexed, 1200,
        "the index must count all 1,200 tables, not just the first 1,000: {index_result:?}"
    );
    assert_eq!(index_result.tables_archived, 0);
    assert_eq!(index_result.errors, None);
    assert_eq!(
        live_count, 1200,
        "all 1,200 tables must remain live in the catalog"
    );
    assert_eq!(
        wide_metadata
            .get("columns")
            .and_then(|columns| columns.as_array())
            .map(Vec::len),
        Some(1200),
        "the cached wide table must keep all 1,200 columns"
    );
    assert_eq!(
        wide_metadata["columns"][1199]["name"],
        json!("column_1199")
    );
    assert_eq!(persisted_status, "idle");
}
