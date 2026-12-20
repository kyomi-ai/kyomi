// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared Postgres test-pool skip helper for migration regression tests.

/// Connect to the shared Postgres test pool, or return `None` when it is
/// unavailable unless `KYOMI_REQUIRE_POSTGRES_TESTS=1` makes it mandatory.
pub async fn postgres_test_pool_or_skip(label: &str) -> Option<sqlx::PgPool> {
    let db = match kyomi_core::test_db::connect_test_pool().await {
        Ok(db) => db,
        Err(error) => {
            assert_ne!(
                kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_REQUIRE_POSTGRES_TESTS"))
                    .as_deref(),
                Ok("1"),
                "required Postgres unavailable: {error}"
            );
            eprintln!("SKIP: {label} — Postgres unavailable: {error}");
            return None;
        }
    };
    let kyomi_core::DbPool::Postgres(pool) = db else {
        panic!("Postgres required");
    };
    Some(pool)
}
