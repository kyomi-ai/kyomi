// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared SQLite migrator cut-off helper for migration regression tests.

use std::borrow::Cow;
use std::path::Path;

use sqlx::migrate::Migrator;

/// Resolve every migration in `apps/server/migrations-sqlite` at runtime and
/// return a [`Migrator`] restricted to versions `<= version_limit`.
pub async fn sqlite_migrator_up_to(version_limit: i64) -> Migrator {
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
        "version_limit {version_limit} excluded every migration — check TARGET_MIGRATION_VERSION"
    );
    Migrator {
        migrations: Cow::Owned(restricted),
        ..full
    }
}
