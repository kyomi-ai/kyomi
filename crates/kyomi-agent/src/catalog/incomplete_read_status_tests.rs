// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1064: an index that could not read every table/column must never
//! report itself completed — the existing error/failed state is used instead,
//! including when other tables in the same run indexed successfully.

use async_trait::async_trait;
use kyomi_auth::catalog::helpers::IndexerContext;
use kyomi_auth::catalog::types::{CatalogIndexResult, ColumnEntry, TableEntry};
use kyomi_core::datasource_registry::Deployment;
use kyomi_core::{DbPool, Result};
use kyomi_datasource_server::{DatasourceProvider, QueryResult};
use kyomi_embed::EmbeddingService;
use serde_json::json;

use crate::catalog::traits::{
    index_catalog_sql, CatalogIndexer, ContainerDiscovery, SQLCatalogIndexer,
};

struct OkProvider;

#[async_trait]
impl DatasourceProvider for OkProvider {
    async fn test_connection(&self) -> kyomi_connect_protocol::Result<bool> {
        Ok(true)
    }

    async fn execute_query(
        &self,
        _sql: &str,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _include_total: bool,
        _job_id: Option<&str>,
    ) -> kyomi_connect_protocol::Result<QueryResult> {
        Ok(QueryResult::success_empty())
    }

    async fn close(&self) {}
}

struct ReadFailureIndexer {
    column_failure: bool,
    partial_listing_failure: bool,
}

#[async_trait]
impl CatalogIndexer for ReadFailureIndexer {
    async fn index_catalog(
        &self,
        _ctx: &IndexerContext,
        _db: &DbPool,
        _embedding: &EmbeddingService,
        _user_email: Option<&str>,
        _credentials: Option<&serde_json::Value>,
        _max_tables_per_dataset: Option<usize>,
    ) -> CatalogIndexResult {
        unreachable!("tests drive index_catalog_sql through SQLCatalogIndexer")
    }
}

#[async_trait]
impl SQLCatalogIndexer for ReadFailureIndexer {
    fn container_label(&self) -> &str {
        "schema"
    }

    fn container_config_key(&self) -> &str {
        "catalog_schemas"
    }

    async fn create_provider(
        &self,
        _connection_config: &serde_json::Value,
        _credentials: &serde_json::Value,
        _deployment: Deployment,
        _managed_datasource: Option<kyomi_core::ManagedDatasource>,
    ) -> Result<Box<dyn DatasourceProvider>> {
        Ok(Box::new(OkProvider))
    }

    async fn discover_all_containers(
        &self,
        _provider: &dyn DatasourceProvider,
    ) -> Result<ContainerDiscovery> {
        Ok(ContainerDiscovery::complete(vec!["public".to_string()]))
    }

    async fn get_tables_in_container(
        &self,
        _provider: &dyn DatasourceProvider,
        _container_name: &str,
        _max_tables: Option<usize>,
    ) -> Result<Vec<TableEntry>> {
        Ok(vec![
            TableEntry {
                name: "users".to_string(),
                table_type: Some("BASE TABLE".to_string()),
                dataset_override: None,
            },
            TableEntry {
                name: "events".to_string(),
                table_type: Some("BASE TABLE".to_string()),
                dataset_override: None,
            },
        ])
    }

    async fn get_tables_in_container_with_partial_failures(
        &self,
        _provider: &dyn DatasourceProvider,
        _container_name: &str,
        _max_tables: Option<usize>,
    ) -> Result<(Vec<TableEntry>, Vec<String>)> {
        let mut tables = vec![TableEntry {
            name: "users".to_string(),
            table_type: Some("BASE TABLE".to_string()),
            dataset_override: None,
        }];
        if self.column_failure {
            tables.push(TableEntry {
                name: "events".to_string(),
                table_type: Some("BASE TABLE".to_string()),
                dataset_override: None,
            });
        }
        let partial = if self.partial_listing_failure {
            vec!["Failed to list tables in schema 'public.other': permission denied".to_string()]
        } else {
            Vec::new()
        };
        Ok((tables, partial))
    }

    async fn get_table_columns(
        &self,
        _provider: &dyn DatasourceProvider,
        _container_name: &str,
        table_name: &str,
    ) -> Result<Vec<ColumnEntry>> {
        if self.column_failure && table_name == "events" {
            return Err(kyomi_core::Error::DatasourceConnection(
                "permission denied for table events".to_string(),
            ));
        }
        Ok(vec![ColumnEntry {
            name: "id".to_string(),
            col_type: Some("number".to_string()),
            native_type: Some("INTEGER".to_string()),
            description: None,
        }])
    }

    fn get_project_id(&self, ctx: &IndexerContext) -> String {
        ctx.connection_config
            .get("database")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    }
}

/// Seed a SQLite catalog database with one pre-cached table (`users`) whose
/// schema and embedding match what the mock indexer returns, so caching it
/// takes the unchanged-schema skip branch and genuinely counts as indexed on
/// this SQLite pool (where new embeddings cannot be stored).
async fn seed_catalog_db() -> (DbPool, IndexerContext) {
    let db = DbPool::connect("sqlite::memory:")
        .await
        .expect("connect in-memory sqlite");
    let DbPool::Sqlite(sq) = &db else {
        unreachable!("expected sqlite pool");
    };

    sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'u1@test.local')")
        .execute(sq)
        .await
        .expect("insert user");
    sqlx::query(
        "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ('ws1', 'WS', 'u1')",
    )
    .execute(sq)
    .await
    .expect("insert workspace");
    sqlx::query(
        "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
         VALUES ('ds1', 'ws1', 'RS', 'redshift', 'rs')",
    )
    .execute(sq)
    .await
    .expect("insert datasource_config");

    let insert_result = sqlx::query(
        r#"
        INSERT INTO datasource_table_cache
            (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
        VALUES ('ws1', 'ds1', 'analytics', 'public', 'users', ?, 0)
        "#,
    )
    .bind(
        json!({
            "table_name": "users",
            "dataset_id": "public",
            "project_id": "analytics",
            "table_type": "BASE TABLE",
            "columns": [
                {"name": "id", "type": "number", "native_type": "INTEGER", "description": ""}
            ],
        })
        .to_string(),
    )
    .execute(sq)
    .await
    .expect("seed users cache row");
    let users_cache_id = insert_result.last_insert_rowid();
    sqlx::query(
        r#"
        INSERT INTO datasource_search_embeddings
            (table_cache_id, workspace_id, project_id, dataset_id, table_id, entry_type, text, weight, embedding, datasource_config_id)
        VALUES (?, 'ws1', 'analytics', 'public', 'users', 'schema_table', 'public.users', 1.0, ?, 'ds1')
        "#,
    )
    .bind(users_cache_id)
    .bind(vec![0u8; 4])
    .execute(sq)
    .await
    .expect("seed users embedding row");

    let ctx = IndexerContext {
        connection_type: "direct".to_string(),
        workspace_id: "ws1".to_string(),
        datasource_config_id: "ds1".to_string(),
        connection_config: json!({ "database": "analytics" }),
        encryption_key: std::sync::Arc::new([0u8; 32]),
        deployment: Deployment::SelfHosted,
        managed_datasource: None,
    };
    (db, ctx)
}

async fn persisted_status(db: &DbPool) -> String {
    let DbPool::Sqlite(sq) = db else {
        unreachable!("expected sqlite pool");
    };
    sqlx::query_scalar("SELECT catalog_refresh_status FROM datasource_configs WHERE id = 'ds1'")
        .fetch_one(sq)
        .await
        .expect("read datasource status")
}

async fn current_progress_error(db: &DbPool) -> String {
    let DbPool::Sqlite(sq) = db else {
        unreachable!("expected sqlite pool");
    };
    let raw: String = sqlx::query_scalar(
        "SELECT catalog_refresh_progress FROM datasource_configs WHERE id = 'ds1'",
    )
    .fetch_one(sq)
    .await
    .expect("read progress");
    let envelope: serde_json::Value = serde_json::from_str(&raw).expect("valid progress envelope");
    envelope
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn a_failed_column_read_never_reports_the_index_complete() {
    let (db, ctx) = seed_catalog_db().await;
    let embedding = EmbeddingService::new().expect("load embedding model");

    let result = index_catalog_sql(
        &ReadFailureIndexer {
            column_failure: true,
            partial_listing_failure: false,
        },
        &ctx,
        &db,
        &embedding,
        None,
        Some(&json!({ "user": "x", "password": "y" })),
        None,
    )
    .await;

    assert_eq!(
        result.tables_indexed, 1,
        "users must still index through the unchanged-schema skip branch"
    );
    assert_eq!(
        result.status, "error",
        "a column listing that failed must not report the index completed: {result:?}"
    );
    let errors = result.errors.as_deref().unwrap_or_default();
    assert!(
        errors.iter().any(|e| e.contains("events") && e.contains("permission denied")),
        "the failed column read must remain in the errors: {errors:?}"
    );
    assert_eq!(persisted_status(&db).await, "failed");
    assert!(
        current_progress_error(&db).await.contains("events"),
        "the persisted failure reason must name the failed read"
    );
}

#[tokio::test]
async fn a_partial_table_listing_gap_never_reports_the_index_complete() {
    let (db, ctx) = seed_catalog_db().await;
    let embedding = EmbeddingService::new().expect("load embedding model");

    let result = index_catalog_sql(
        &ReadFailureIndexer {
            column_failure: false,
            partial_listing_failure: true,
        },
        &ctx,
        &db,
        &embedding,
        None,
        Some(&json!({ "user": "x", "password": "y" })),
        None,
    )
    .await;

    assert_eq!(result.tables_indexed, 1);
    assert_eq!(
        result.status, "error",
        "a partial table listing must not report the index completed: {result:?}"
    );
    let errors = result.errors.as_deref().unwrap_or_default();
    assert!(
        errors.iter().any(|e| e.contains("public.other") && e.contains("permission denied")),
        "the partial listing failure must remain in the errors: {errors:?}"
    );
    assert_eq!(persisted_status(&db).await, "failed");
    assert!(
        current_progress_error(&db).await.contains("public.other"),
        "the persisted failure reason must name the partial listing failure"
    );
}
