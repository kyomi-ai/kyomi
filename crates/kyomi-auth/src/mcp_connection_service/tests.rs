// SPDX-License-Identifier: AGPL-3.0-or-later

//! The real services on both databases. Postgres runs against this worktree's
//! private test database and is skipped, visibly, when none is reachable.
use std::time::Duration;

use kyomi_core::enums::{SubscriptionStatus, SubscriptionTier, WorkspaceRole};
use kyomi_core::{DbPool, Error, db_execute, db_fetch_all, db_fetch_scalar};

use super::*;
use crate::middleware::WorkspaceContext;
use crate::test_pg::{cleanup_workspace_and_users_pg, postgres_pool, unique_test_id};
use crate::test_support::test_key;

const ENDPOINT: &str = "https://mcp.example.com/mcp";
const OTHER_ENDPOINT: &str = "https://other.example.com/mcp";

/// What a user resolves on a connection, with the secret opened.
#[derive(Debug)]
pub(crate) struct Resolved {
    pub(crate) endpoint: String,
    pub(crate) auth_kind: McpAuthKind,
    pub(crate) credential_mode: McpCredentialMode,
    pub(crate) credential: Option<ResolvedCredential>,
}
#[derive(Debug)]
pub(crate) struct ResolvedCredential {
    pub(crate) secret: McpSecret,
    pub(crate) needs_sign_in: bool,
}

pub(crate) async fn resolve_credential(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
    id: &str,
    key: &[u8; 32],
) -> Result<Resolved> {
    let stored = stored_connection(pool, workspace_id, user_id, id).await?;
    let credential = stored
        .credential
        .map(|row| {
            Ok::<_, Error>(ResolvedCredential {
                secret: McpSecret(crate::encryption::decrypt(&row.encrypted_secret, key)?),
                needs_sign_in: row.needs_sign_in,
            })
        })
        .transpose()?;
    Ok(Resolved {
        endpoint: stored.endpoint,
        auth_kind: stored.auth_kind,
        credential_mode: stored.credential_mode,
        credential,
    })
}

/// Two workspaces: `ws` with an admin and members `a` and `b`, and `other` with
/// its own admin, who is not a member of `ws`.
pub(crate) struct Fixture {
    pub(crate) db: DbPool,
    pub(crate) ws: String,
    other_ws: String,
    pub(crate) admin: AuthUser,
    pub(crate) a: AuthUser,
    pub(crate) b: AuthUser,
    pub(crate) outsider: AuthUser,
    sqlite_dir: Option<std::path::PathBuf>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(dir) = &self.sqlite_dir {
            // Best effort: a leftover temporary directory harms nothing.
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn auth(user_id: &str, workspace_id: &str, role: WorkspaceRole) -> AuthUser {
    AuthUser {
        user_id: user_id.to_string(),
        email: format!("{user_id}@test.local"),
        name: None,
        roles: Vec::new(),
        active: true,
        verified: true,
        workspace: WorkspaceContext {
            workspace_id: Some(workspace_id.to_string()),
            workspace_name: None,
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

pub(crate) async fn add_user(db: &DbPool, user_id: &str) {
    db_execute!(
        db,
        "INSERT INTO users (user_id, email, active) VALUES ($1, $2, TRUE)",
        user_id,
        format!("{user_id}@test.local")
    )
    .unwrap();
}

pub(crate) async fn add_member(db: &DbPool, ws: &str, user_id: &str, role: &str) {
    db_execute!(
        db,
        "INSERT INTO workspace_users (workspace_id, user_id, role, active) VALUES ($1, $2, $3, TRUE)",
        ws,
        user_id,
        role
    )
    .unwrap();
}

impl Fixture {
    pub(crate) async fn sqlite() -> Self {
        let dir = std::env::temp_dir().join(unique_test_id("db"));
        std::fs::create_dir(&dir).unwrap();
        let db = DbPool::connect(&format!("sqlite://{}/kyomi.db?mode=rwc", dir.display()))
            .await
            .unwrap();
        let mut fixture = Self::seed(db).await;
        fixture.sqlite_dir = Some(dir);
        fixture
    }

    /// A second set of connections to the same database: a concurrent writer,
    /// or another server.
    pub(crate) async fn second_pool(&self) -> DbPool {
        match &self.sqlite_dir {
            Some(dir) => DbPool::connect(&format!("sqlite://{}/kyomi.db", dir.display()))
                .await
                .unwrap(),
            None => kyomi_core::test_db::connect_test_pool().await.unwrap(),
        }
    }

    pub(crate) async fn postgres(test: &str) -> Option<Self> {
        let db = crate::test_pg::postgres_test_pool_or_skip(test).await?;
        Some(Self::seed(db).await)
    }

    async fn seed(db: DbPool) -> Self {
        let _ = kyomi_core::constants::load_with_fallback();
        let (ws, other_ws) = (unique_test_id("ws"), unique_test_id("ws"));
        let (admin, a, b, outsider) = (
            unique_test_id("adm"),
            unique_test_id("a"),
            unique_test_id("b"),
            unique_test_id("out"),
        );
        for user in [&admin, &a, &b, &outsider] {
            add_user(&db, user).await;
        }
        for (workspace, owner) in [(&ws, &admin), (&other_ws, &outsider)] {
            db_execute!(
                db,
                "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ($1, $2, $3)",
                workspace,
                workspace,
                owner
            )
            .unwrap();
        }
        add_member(&db, &ws, &admin, "workspace_admin").await;
        add_member(&db, &ws, &a, "workspace_user").await;
        add_member(&db, &ws, &b, "workspace_user").await;
        add_member(&db, &other_ws, &outsider, "workspace_admin").await;
        Self {
            admin: auth(&admin, &ws, WorkspaceRole::WorkspaceAdmin),
            a: auth(&a, &ws, WorkspaceRole::WorkspaceUser),
            b: auth(&b, &ws, WorkspaceRole::WorkspaceUser),
            outsider: auth(&outsider, &other_ws, WorkspaceRole::WorkspaceAdmin),
            db,
            ws,
            other_ws,
            sqlite_dir: None,
        }
    }

    /// Delete the rows this fixture added to the shared Postgres test database.
    pub(crate) async fn cleanup(self) {
        if self.sqlite_dir.is_some() {
            return;
        }
        let pg = postgres_pool(&self.db);
        for (ws, users) in [
            (&self.ws, vec![&self.admin, &self.a, &self.b]),
            (&self.other_ws, vec![&self.outsider]),
        ] {
            db_execute!(
                self.db,
                "DELETE FROM workspace_users WHERE workspace_id = $1",
                ws
            )
            .unwrap();
            let users: Vec<&str> = users.iter().map(|u| u.user_id.as_str()).collect();
            cleanup_workspace_and_users_pg(pg, ws, &users).await;
        }
    }

    fn input(&self, name: &str, mode: McpCredentialMode) -> NewMcpConnection {
        NewMcpConnection {
            name: name.to_string(),
            slug: None,
            endpoint: ENDPOINT.to_string(),
            auth_kind: McpAuthKind::Bearer,
            credential_mode: mode,
        }
    }

    async fn create(&self, name: &str, mode: McpCredentialMode) -> McpConnection {
        create_connection(
            &self.db,
            &self.admin,
            Deployment::KyomiCloud,
            self.input(name, mode),
        )
        .await
        .unwrap()
    }

    pub(crate) async fn resolved(&self, user: &AuthUser, id: &str) -> Option<String> {
        resolve_credential(&self.db, &self.ws, &user.user_id, id, &test_key())
            .await
            .unwrap()
            .credential
            .map(|c| c.secret.expose().to_string())
    }

    /// Stored credential rows of a connection.
    pub(crate) async fn rows(&self, id: &str) -> i64 {
        db_fetch_scalar!(
            self.db,
            i64,
            "SELECT COUNT(*) FROM mcp_connection_credentials WHERE connection_id = $1",
            id
        )
        .unwrap()
    }

    pub(crate) async fn pending_sign_ins(&self, id: &str) -> i64 {
        db_fetch_scalar!(
            self.db,
            i64,
            "SELECT COUNT(*) FROM mcp_auth_transactions WHERE connection_id = $1",
            id
        )
        .unwrap()
    }

    /// A pending sign-in row, as `begin_sign_in` writes it.
    async fn start_sign_in(&self, id: &str) {
        db_execute!(
            self.db,
            "INSERT INTO mcp_auth_transactions (state_hash, connection_id, user_id, endpoint, issuer, resource, redirect_uri, encrypted_payload, expires_at) VALUES ($1, $2, $3, $4, 'i', 'r', 'u', 'p', 1)",
            unique_test_id("state"),
            id,
            &self.admin.user_id,
            ENDPOINT
        )
        .unwrap();
    }
}

macro_rules! on_both_databases {
    ($body:ident) => {
        mod $body {
            #[tokio::test]
            async fn sqlite() {
                super::$body(super::Fixture::sqlite().await).await;
            }
            #[tokio::test]
            async fn postgres() {
                if let Some(fixture) = super::Fixture::postgres(stringify!($body)).await {
                    super::$body(fixture).await;
                }
            }
        }
    };
}
pub(crate) use on_both_databases;

/// An edit of `current` that keeps its authentication kind and mode.
fn update(current: &McpConnection, name: &str, endpoint: &str) -> McpConnectionUpdate {
    McpConnectionUpdate {
        name: name.to_string(),
        slug: None,
        endpoint: endpoint.to_string(),
        auth_kind: current.auth_kind,
        credential_mode: current.credential_mode,
        loaded: current.settings(),
    }
}

/// Switch the mode through the one edit, from what is stored now.
async fn set_mode(
    pool: &DbPool,
    auth: &AuthUser,
    id: &str,
    mode: McpCredentialMode,
) -> Result<McpConnection> {
    let current = get_connection(pool, auth, id).await?;
    let mut input = update(&current, &current.name, &current.endpoint);
    input.credential_mode = mode;
    update_connection(pool, auth, Deployment::KyomiCloud, id, input).await
}

async fn create_reads_back_for_every_member(f: Fixture) {
    let created = f.create("Linear Issues", McpCredentialMode::Shared).await;
    assert!(created.connection_id.starts_with("mcp-"));
    assert_eq!(created.workspace_id, f.ws);
    assert_eq!(created.name, "Linear Issues");
    assert_eq!(created.slug, "linear-issues");
    assert_eq!(created.endpoint, ENDPOINT);
    assert_eq!(created.auth_kind, McpAuthKind::Bearer);
    assert_eq!(created.credential_mode, McpCredentialMode::Shared);
    for member in [&f.admin, &f.a] {
        assert_eq!(
            list_connections(&f.db, member).await.unwrap(),
            vec![created.clone()]
        );
        assert_eq!(
            get_connection(&f.db, member, &created.connection_id)
                .await
                .unwrap(),
            created
        );
    }
    f.cleanup().await;
}
on_both_databases!(create_reads_back_for_every_member);

async fn names_and_slugs_are_unique_per_workspace(f: Fixture) {
    f.create("Tracker", McpCredentialMode::Shared).await;
    let second = f.create("Second", McpCredentialMode::Shared).await;
    for (name, slug) in [("Tracker", Some("fresh")), ("Fresh", Some("tracker"))] {
        let mut input = f.input(name, McpCredentialMode::Shared);
        input.slug = slug.map(str::to_string);
        let error = create_connection(&f.db, &f.admin, Deployment::KyomiCloud, input)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    }
    let error = update_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        &second.connection_id,
        update(&second, "Tracker", ENDPOINT),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::Conflict(message) if message.contains("Choose a different name")),
        "{error:?}"
    );
    // A different name whose slug is taken: the person chose no slug, so the
    // message is about the name.
    let error = create_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        f.input("TRACKER!", McpCredentialMode::Shared),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::Conflict(message)
            if message.contains("name") && message.contains("Choose a different name") && !message.contains("slug")),
        "{error:?}"
    );
    // A renamed connection keeps its short name, so its old name stays taken
    // though no connection shows it as a name: the message must say so.
    let first = create_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        f.input("Ledger", McpCredentialMode::Shared),
    )
    .await
    .unwrap();
    update_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        &first.connection_id,
        update(&first, "Issues", ENDPOINT),
    )
    .await
    .unwrap();
    let error = create_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        f.input("Ledger", McpCredentialMode::Shared),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::Conflict(message) if message.contains("short name")),
        "{error:?}"
    );
    // The other workspace may use the same name and slug.
    create_connection(
        &f.db,
        &f.outsider,
        Deployment::KyomiCloud,
        f.input("Tracker", McpCredentialMode::Shared),
    )
    .await
    .unwrap();
    f.cleanup().await;
}
on_both_databases!(names_and_slugs_are_unique_per_workspace);

async fn invalid_input_is_refused(f: Fixture) {
    for name in ["", " padded "] {
        let error = create_connection(
            &f.db,
            &f.admin,
            Deployment::KyomiCloud,
            f.input(name, McpCredentialMode::Shared),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Error::BadRequest(_)), "{name:?} {error:?}");
    }
    // A name with no ASCII letter or digit gives no slug: the message says what
    // to change in the name, which is all the Settings page asks for.
    let error = create_connection(
        &f.db,
        &f.admin,
        Deployment::KyomiCloud,
        f.input("日本", McpCredentialMode::Shared),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, Error::BadRequest(message)
            if message.contains("Change the name") && !message.contains("slug")),
        "{error:?}"
    );
    let mut input = f.input("日本", McpCredentialMode::Shared);
    input.slug = Some("nihon".into());
    assert_eq!(
        create_connection(&f.db, &f.admin, Deployment::KyomiCloud, input)
            .await
            .unwrap()
            .slug,
        "nihon"
    );
    let mut input = f.input("Bad slug", McpCredentialMode::Shared);
    input.slug = Some("Not A Slug".into());
    let error = create_connection(&f.db, &f.admin, Deployment::KyomiCloud, input)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::BadRequest(_)), "{error:?}");
    f.cleanup().await;
}
on_both_databases!(invalid_input_is_refused);

/// A server's OAuth resource is compared exactly, so a root address keeps the
/// spelling that was typed.
async fn a_root_address_is_stored_as_typed(f: Fixture) {
    for (index, (typed, stored)) in [
        ("https://mcp.example.com", "https://mcp.example.com"),
        ("https://mcp.example.com/", "https://mcp.example.com/"),
        ("HTTPS://MCP.example.com:443", "https://mcp.example.com"),
        ("https://mcp.example.com/mcp", "https://mcp.example.com/mcp"),
        ("https://mcp.example.com/mcp/", "https://mcp.example.com/mcp/"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut input = f.input(&format!("root {index}"), McpCredentialMode::Shared);
        input.endpoint = typed.to_string();
        let created = create_connection(&f.db, &f.admin, Deployment::KyomiCloud, input)
            .await
            .unwrap();
        assert_eq!(created.endpoint, stored, "{typed}");
    }
    f.cleanup().await;
}
on_both_databases!(a_root_address_is_stored_as_typed);

async fn addresses_follow_the_deployment(f: Fixture) {
    let cases: &[(&str, McpAuthKind, bool, bool)] = &[
        // address, sign-in kind, allowed on Kyomi Cloud, allowed self-hosted
        (
            "https://mcp.example.com/mcp",
            McpAuthKind::Bearer,
            true,
            true,
        ),
        (
            "http://localhost:4000/mcp",
            McpAuthKind::Bearer,
            false,
            true,
        ),
        ("http://10.0.0.5/mcp", McpAuthKind::None, false, true),
        // Sign-in always needs HTTPS.
        ("http://10.0.0.5/mcp", McpAuthKind::Oauth, false, false),
        ("https://10.0.0.5/mcp", McpAuthKind::Oauth, true, true),
        ("ftp://mcp.example.com/mcp", McpAuthKind::None, false, false),
        (
            "https://user:pw@example.com/mcp",
            McpAuthKind::None,
            false,
            false,
        ),
        (
            "https://mcp.example.com/mcp?key=x",
            McpAuthKind::None,
            false,
            false,
        ),
        (
            "https://mcp.example.com/mcp#x",
            McpAuthKind::None,
            false,
            false,
        ),
        ("not a url", McpAuthKind::None, false, false),
    ];
    for (index, (address, auth_kind, cloud, self_hosted)) in cases.iter().enumerate() {
        for (deployment, allowed) in [
            (Deployment::KyomiCloud, cloud),
            (Deployment::SelfHosted, self_hosted),
        ] {
            let mut input = f.input(
                &format!("c{index}{deployment:?}"),
                McpCredentialMode::Shared,
            );
            input.endpoint = address.to_string();
            input.auth_kind = *auth_kind;
            let result = create_connection(&f.db, &f.admin, deployment, input).await;
            assert_eq!(
                result.is_ok(),
                *allowed,
                "{address} {auth_kind:?} {deployment:?} {result:?}"
            );
        }
    }
    f.cleanup().await;
}
on_both_databases!(addresses_follow_the_deployment);

async fn managing_needs_permission_and_stays_in_the_workspace(f: Fixture) {
    let connection = f.create("Tracker", McpCredentialMode::Shared).await;
    let id = connection.connection_id.as_str();
    let key = test_key();

    // A member of the workspace without the permission.
    let refusals = [
        create_connection(
            &f.db,
            &f.a,
            Deployment::KyomiCloud,
            f.input("Mine", McpCredentialMode::Shared),
        )
        .await
        .unwrap_err(),
        update_connection(
            &f.db,
            &f.a,
            Deployment::KyomiCloud,
            id,
            update(&connection, "Renamed", OTHER_ENDPOINT),
        )
        .await
        .unwrap_err(),
        set_mode(&f.db, &f.a, id, McpCredentialMode::Private)
            .await
            .unwrap_err(),
        delete_connection(&f.db, &f.a, id).await.unwrap_err(),
        set_shared_token(&f.db, &f.a, id, ENDPOINT, "token-a", &key)
            .await
            .unwrap_err(),
    ];
    for error in refusals {
        assert!(matches!(error, Error::Forbidden(_)), "{error:?}");
    }

    // An admin, and a member, of another workspace.
    assert!(
        list_connections(&f.db, &f.outsider)
            .await
            .unwrap()
            .is_empty()
    );
    let refusals = [
        get_connection(&f.db, &f.outsider, id)
            .await
            .map(|_| ())
            .unwrap_err(),
        update_connection(
            &f.db,
            &f.outsider,
            Deployment::KyomiCloud,
            id,
            update(&connection, "Renamed", OTHER_ENDPOINT),
        )
        .await
        .map(|_| ())
        .unwrap_err(),
        set_mode(&f.db, &f.outsider, id, McpCredentialMode::Private)
            .await
            .map(|_| ())
            .unwrap_err(),
        delete_connection(&f.db, &f.outsider, id).await.unwrap_err(),
        set_shared_token(&f.db, &f.outsider, id, ENDPOINT, "token-o", &key)
            .await
            .unwrap_err(),
        set_own_token(&f.db, &f.outsider, id, ENDPOINT, "token-o", &key)
            .await
            .unwrap_err(),
        clear_own_token(&f.db, &f.outsider, id).await.unwrap_err(),
        resolve_credential(&f.db, &f.other_ws, &f.outsider.user_id, id, &key)
            .await
            .map(|_| ())
            .unwrap_err(),
    ];
    for error in refusals {
        assert!(matches!(error, Error::NotFound(_)), "{error:?}");
    }
    assert_eq!(
        get_connection(&f.db, &f.admin, id).await.unwrap(),
        connection
    );
    assert_eq!(f.rows(id).await, 0);

    delete_connection(&f.db, &f.admin, id).await.unwrap();
    assert!(list_connections(&f.db, &f.admin).await.unwrap().is_empty());
    f.cleanup().await;
}
on_both_databases!(managing_needs_permission_and_stays_in_the_workspace);

async fn shared_token_resolves_for_every_member(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Shared)
        .await
        .connection_id;
    for user in [&f.admin, &f.a, &f.b] {
        assert_eq!(f.resolved(user, &id).await, None);
    }
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared-1", &test_key())
        .await
        .unwrap();
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared-2", &test_key())
        .await
        .unwrap();
    assert_eq!(f.rows(&id).await, 1);
    for user in [&f.admin, &f.a, &f.b] {
        assert_eq!(f.resolved(user, &id).await.as_deref(), Some("shared-2"));
    }
    // A shared connection takes no personal token.
    let error = set_own_token(&f.db, &f.a, &id, ENDPOINT, "own", &test_key())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    assert_eq!(f.rows(&id).await, 1);
    f.cleanup().await;
}
on_both_databases!(shared_token_resolves_for_every_member);

async fn private_tokens_resolve_only_for_their_owner(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Private)
        .await
        .connection_id;
    set_own_token(&f.db, &f.a, &id, ENDPOINT, "token-a", &test_key())
        .await
        .unwrap();
    assert_eq!(f.resolved(&f.a, &id).await.as_deref(), Some("token-a"));
    assert_eq!(f.resolved(&f.b, &id).await, None);
    assert_eq!(f.resolved(&f.admin, &id).await, None);
    set_own_token(&f.db, &f.b, &id, ENDPOINT, "token-b", &test_key())
        .await
        .unwrap();
    assert_eq!(f.resolved(&f.a, &id).await.as_deref(), Some("token-a"));
    assert_eq!(f.resolved(&f.b, &id).await.as_deref(), Some("token-b"));
    // A private connection takes no shared token.
    let error = set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared", &test_key())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    assert_eq!(f.rows(&id).await, 2);
    clear_own_token(&f.db, &f.a, &id).await.unwrap();
    clear_own_token(&f.db, &f.a, &id).await.unwrap();
    assert_eq!(f.resolved(&f.a, &id).await, None);
    assert_eq!(f.resolved(&f.b, &id).await.as_deref(), Some("token-b"));
    f.cleanup().await;
}
on_both_databases!(private_tokens_resolve_only_for_their_owner);

async fn removed_and_deactivated_users_resolve_nothing(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Shared)
        .await
        .connection_id;
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared", &test_key())
        .await
        .unwrap();
    db_execute!(
        f.db,
        "UPDATE workspace_users SET active = FALSE WHERE workspace_id = $1 AND user_id = $2",
        &f.ws,
        &f.a.user_id
    )
    .unwrap();
    db_execute!(
        f.db,
        "UPDATE users SET active = FALSE WHERE user_id = $1",
        &f.b.user_id
    )
    .unwrap();
    for user in [&f.a, &f.b, &f.outsider] {
        let error = resolve_credential(&f.db, &f.ws, &user.user_id, &id, &test_key())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::NotFound(_)), "{error:?}");
    }
    assert_eq!(f.resolved(&f.admin, &id).await.as_deref(), Some("shared"));
    f.cleanup().await;
}
on_both_databases!(removed_and_deactivated_users_resolve_nothing);

async fn resolve_reports_the_address_and_the_sign_in_flag(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Shared)
        .await
        .connection_id;
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared", &test_key())
        .await
        .unwrap();
    db_execute!(
        f.db,
        "UPDATE mcp_connection_credentials SET needs_sign_in = TRUE WHERE connection_id = $1",
        &id
    )
    .unwrap();
    let resolved = resolve_credential(&f.db, &f.ws, &f.a.user_id, &id, &test_key())
        .await
        .unwrap();
    assert_eq!(resolved.endpoint, ENDPOINT);
    assert_eq!(resolved.auth_kind, McpAuthKind::Bearer);
    assert_eq!(resolved.credential_mode, McpCredentialMode::Shared);
    assert!(resolved.credential.unwrap().needs_sign_in);
    // A newly entered token clears the flag.
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "new", &test_key())
        .await
        .unwrap();
    let resolved = resolve_credential(&f.db, &f.ws, &f.a.user_id, &id, &test_key())
        .await
        .unwrap();
    assert!(!resolved.credential.unwrap().needs_sign_in);
    f.cleanup().await;
}
on_both_databases!(resolve_reports_the_address_and_the_sign_in_flag);

async fn connections_without_a_token_refuse_one(f: Fixture) {
    for (index, auth_kind) in [McpAuthKind::None, McpAuthKind::Oauth]
        .into_iter()
        .enumerate()
    {
        let mut input = f.input(&format!("c{index}"), McpCredentialMode::Shared);
        input.auth_kind = auth_kind;
        let id = create_connection(&f.db, &f.admin, Deployment::KyomiCloud, input)
            .await
            .unwrap()
            .connection_id;
        let error = set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "token", &test_key())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::BadRequest(_)), "{error:?}");
        assert_eq!(f.rows(&id).await, 0);
        assert_eq!(f.resolved(&f.a, &id).await, None);
    }
    f.cleanup().await;
}
on_both_databases!(connections_without_a_token_refuse_one);

async fn switching_mode_deletes_stored_credentials(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Private)
        .await
        .connection_id;
    set_own_token(&f.db, &f.a, &id, ENDPOINT, "token-a", &test_key())
        .await
        .unwrap();
    set_own_token(&f.db, &f.b, &id, ENDPOINT, "token-b", &test_key())
        .await
        .unwrap();
    f.start_sign_in(&id).await;
    // Setting the mode it already has changes nothing.
    set_mode(&f.db, &f.admin, &id, McpCredentialMode::Private)
        .await
        .unwrap();
    assert_eq!((f.rows(&id).await, f.pending_sign_ins(&id).await), (2, 1));
    let switched = set_mode(&f.db, &f.admin, &id, McpCredentialMode::Shared)
        .await
        .unwrap();
    assert_eq!(switched.credential_mode, McpCredentialMode::Shared);
    assert_eq!((f.rows(&id).await, f.pending_sign_ins(&id).await), (0, 0));
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared", &test_key())
        .await
        .unwrap();
    set_mode(&f.db, &f.admin, &id, McpCredentialMode::Private)
        .await
        .unwrap();
    assert_eq!(f.rows(&id).await, 0);
    assert_eq!(f.resolved(&f.a, &id).await, None);
    f.cleanup().await;
}
on_both_databases!(switching_mode_deletes_stored_credentials);

async fn editing_deletes_credentials_only_for_a_new_address_or_kind(f: Fixture) {
    let created = f.create("Tracker", McpCredentialMode::Shared).await;
    let id = created.connection_id.clone();
    let cloud = Deployment::KyomiCloud;
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared", &test_key())
        .await
        .unwrap();
    f.start_sign_in(&id).await;

    // A rename, and the same address written differently, keep everything.
    let renamed = update_connection(
        &f.db,
        &f.admin,
        cloud,
        &id,
        update(&created, "Renamed", "https://MCP.example.com:443/mcp"),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            renamed.name.as_str(),
            renamed.slug.as_str(),
            renamed.endpoint.as_str()
        ),
        ("Renamed", "tracker", ENDPOINT)
    );
    assert_eq!((f.rows(&id).await, f.pending_sign_ins(&id).await), (1, 1));
    assert_eq!(f.resolved(&f.a, &id).await.as_deref(), Some("shared"));

    // A refused edit keeps them too, although it asks for a new address.
    f.create("Taken", McpCredentialMode::Shared).await;
    let error = update_connection(&f.db, &f.admin, cloud, &id, update(&renamed, "Taken", OTHER_ENDPOINT))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    assert_eq!((f.rows(&id).await, f.pending_sign_ins(&id).await), (1, 1));

    let moved = update_connection(
        &f.db,
        &f.admin,
        cloud,
        &id,
        update(&renamed, "Renamed", OTHER_ENDPOINT),
    )
    .await
    .unwrap();
    assert_eq!(moved.endpoint, OTHER_ENDPOINT);
    assert_eq!((f.rows(&id).await, f.pending_sign_ins(&id).await), (0, 0));

    set_shared_token(&f.db, &f.admin, &id, OTHER_ENDPOINT, "shared", &test_key())
        .await
        .unwrap();
    f.start_sign_in(&id).await;
    let mut input = update(&moved, "Renamed", OTHER_ENDPOINT);
    input.auth_kind = McpAuthKind::None;
    update_connection(&f.db, &f.admin, cloud, &id, input)
        .await
        .unwrap();
    assert_eq!((f.rows(&id).await, f.pending_sign_ins(&id).await), (0, 0));
    f.cleanup().await;
}
on_both_databases!(editing_deletes_credentials_only_for_a_new_address_or_kind);

/// Someone else changed the address, kind or mode after the form was opened:
/// saving the form changes nothing, so it cannot put the old value back and
/// clear the sign-ins without a warning.
async fn an_edit_from_stale_settings_changes_nothing(f: Fixture) {
    let cloud = Deployment::KyomiCloud;
    let opened = f.create("Tracker", McpCredentialMode::Shared).await;
    let id = opened.connection_id.clone();
    let mut kind = update(&opened, "Tracker", ENDPOINT);
    kind.auth_kind = McpAuthKind::Oauth;
    let mut mode = update(&opened, "Tracker", ENDPOINT);
    mode.credential_mode = McpCredentialMode::Private;
    for someone_elses in [update(&opened, "Tracker", OTHER_ENDPOINT), kind, mode] {
        let changed = update_connection(&f.db, &f.admin, cloud, &id, someone_elses)
            .await
            .unwrap();
        f.start_sign_in(&id).await;
        let error = update_connection(
            &f.db,
            &f.admin,
            cloud,
            &id,
            update(&opened, "Renamed", ENDPOINT),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, Error::Conflict(message)
                if message == "This connection was changed by someone else. Reload and try again."),
            "{error:?}"
        );
        assert_eq!(get_connection(&f.db, &f.admin, &id).await.unwrap(), changed);
        assert_eq!(f.pending_sign_ins(&id).await, 1);
        // Back to what the form was opened on, which clears the sign-in.
        let mut back = update(&changed, "Tracker", ENDPOINT);
        back.auth_kind = opened.auth_kind;
        back.credential_mode = opened.credential_mode;
        update_connection(&f.db, &f.admin, cloud, &id, back)
            .await
            .unwrap();
        assert_eq!(f.pending_sign_ins(&id).await, 0);
    }
    f.cleanup().await;
}
on_both_databases!(an_edit_from_stale_settings_changes_nothing);

async fn deleting_removes_credentials_and_sign_ins(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Shared)
        .await
        .connection_id;
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared", &test_key())
        .await
        .unwrap();
    f.start_sign_in(&id).await;
    delete_connection(&f.db, &f.admin, &id).await.unwrap();
    assert_eq!((f.rows(&id).await, f.pending_sign_ins(&id).await), (0, 0));
    f.cleanup().await;
}
on_both_databases!(deleting_removes_credentials_and_sign_ins);

async fn deleting_the_workspace_removes_its_connections(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Shared)
        .await
        .connection_id;
    set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "shared", &test_key())
        .await
        .unwrap();
    db_execute!(
        f.db,
        "DELETE FROM workspace_users WHERE workspace_id = $1",
        &f.ws
    )
    .unwrap();
    db_execute!(
        f.db,
        "DELETE FROM workspaces WHERE workspace_id = $1",
        &f.ws
    )
    .unwrap();
    let left: i64 = db_fetch_scalar!(
        f.db,
        i64,
        "SELECT COUNT(*) FROM mcp_connections WHERE connection_id = $1",
        &id
    )
    .unwrap();
    assert_eq!((left, f.rows(&id).await), (0, 0));
    f.cleanup().await;
}
on_both_databases!(deleting_the_workspace_removes_its_connections);

async fn no_return_value_or_error_carries_a_secret(f: Fixture) {
    const TOKEN: &str = "sk-very-secret-token";
    let key = test_key();
    let mut seen: Vec<String> = Vec::new();
    macro_rules! record {
        ($value:expr) => {
            seen.push(format!("{:?}", $value))
        };
    }

    let created = f.create("Tracker", McpCredentialMode::Private).await;
    let id = created.connection_id.clone();
    record!(
        set_own_token(&f.db, &f.a, &id, ENDPOINT, TOKEN, &key)
            .await
            .unwrap()
    );
    let ciphertext: Vec<(String,)> = db_fetch_all!(
        f.db,
        (String,),
        "SELECT encrypted_secret FROM mcp_connection_credentials WHERE connection_id = $1",
        &id
    )
    .unwrap();
    assert_ne!(ciphertext[0].0, TOKEN, "the token is stored encrypted");

    for value in [
        created.clone(),
        get_connection(&f.db, &f.a, &id).await.unwrap(),
        update_connection(
            &f.db,
            &f.admin,
            Deployment::KyomiCloud,
            &id,
            update(&created, "Tracker", ENDPOINT),
        )
        .await
        .unwrap(),
        set_mode(&f.db, &f.admin, &id, McpCredentialMode::Private)
            .await
            .unwrap(),
    ] {
        seen.push(serde_json::to_string(&value).unwrap());
        record!(value);
    }
    seen.push(serde_json::to_string(&list_connections(&f.db, &f.a).await.unwrap()).unwrap());
    record!(
        resolve_credential(&f.db, &f.ws, &f.a.user_id, &id, &key)
            .await
            .unwrap()
    );

    record!(
        set_own_token(&f.db, &f.a, &id, OTHER_ENDPOINT, TOKEN, &key)
            .await
            .unwrap_err()
    );
    record!(
        set_own_token(&f.db, &f.a, &id, ENDPOINT, &format!("{TOKEN} x"), &key)
            .await
            .unwrap_err()
    );
    record!(
        set_shared_token(&f.db, &f.admin, &id, ENDPOINT, TOKEN, &key)
            .await
            .unwrap_err()
    );
    record!(
        set_shared_token(&f.db, &f.a, &id, ENDPOINT, TOKEN, &key)
            .await
            .unwrap_err()
    );
    record!(
        set_own_token(&f.db, &f.outsider, &id, ENDPOINT, TOKEN, &key)
            .await
            .unwrap_err()
    );
    record!(
        resolve_credential(&f.db, &f.ws, &f.a.user_id, &id, &[7u8; 32])
            .await
            .unwrap_err()
    );
    let mut input = f.input("Leaky", McpCredentialMode::Shared);
    input.endpoint = format!("https://user:{TOKEN}@example.com/mcp");
    record!(
        create_connection(&f.db, &f.admin, Deployment::KyomiCloud, input)
            .await
            .unwrap_err()
    );
    record!(
        update_connection(
            &f.db,
            &f.admin,
            Deployment::KyomiCloud,
            &id,
            update(&get_connection(&f.db, &f.admin, &id).await.unwrap(), "Tracker", &format!("https://mcp.example.com/?t={TOKEN}"))
        )
        .await
        .unwrap_err()
    );

    for text in &seen {
        assert!(
            !text.contains(TOKEN) && !text.contains(&ciphertext[0].0),
            "{text}"
        );
    }
    f.cleanup().await;
}
on_both_databases!(no_return_value_or_error_carries_a_secret);

/// Run `save` while another writer holds an uncommitted `change` to the
/// connection, then commit the change. Returns what `save` returned.
pub(crate) async fn save_during_change(
    f: &Fixture,
    change: &str,
    id: &str,
    save: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    // A second set of connections, so the writer really is concurrent.
    let other = f.second_pool().await;
    let delete = "DELETE FROM mcp_connection_credentials WHERE connection_id = $1";
    let delete_sign_ins = "DELETE FROM mcp_auth_transactions WHERE connection_id = $1";
    let commit = |save_started: tokio::sync::oneshot::Receiver<()>| async move {
        db_with_pool!(other, |p| {
            let mut tx = p.begin().await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(change.to_string()))
                .bind(id)
                .execute(&mut *tx)
                .await
                .unwrap();
            for statement in [delete, delete_sign_ins] {
                sqlx::query(statement)
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            save_started.await.unwrap();
            // Long enough for the save to reach the lock the change holds.
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.commit().await.unwrap();
        })
    };
    let (started, waiting) = tokio::sync::oneshot::channel();
    let change_done = commit(waiting);
    let save = async {
        // Give the change time to take its lock first.
        tokio::time::sleep(Duration::from_millis(100)).await;
        started.send(()).unwrap();
        save.await
    };
    tokio::join!(change_done, save).1
}

async fn a_save_racing_an_address_change_stores_nothing(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Shared)
        .await
        .connection_id;
    let change = format!(
        "UPDATE mcp_connections SET endpoint = '{OTHER_ENDPOINT}' WHERE connection_id = $1"
    );
    let key = test_key();
    let error = save_during_change(
        &f,
        &change,
        &id,
        set_shared_token(&f.db, &f.admin, &id, ENDPOINT, "old-token", &key),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    assert_eq!(f.rows(&id).await, 0);
    f.cleanup().await;
}
on_both_databases!(a_save_racing_an_address_change_stores_nothing);

async fn a_save_racing_a_mode_switch_stores_nothing(f: Fixture) {
    let shared = f
        .create("Shared", McpCredentialMode::Shared)
        .await
        .connection_id;
    let private = f
        .create("Private", McpCredentialMode::Private)
        .await
        .connection_id;
    let key = test_key();
    let change = "UPDATE mcp_connections SET credential_mode = 'private' WHERE connection_id = $1";
    let error = save_during_change(
        &f,
        change,
        &shared,
        set_shared_token(&f.db, &f.admin, &shared, ENDPOINT, "t", &key),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    let change = "UPDATE mcp_connections SET credential_mode = 'shared' WHERE connection_id = $1";
    let error = save_during_change(
        &f,
        change,
        &private,
        set_own_token(&f.db, &f.a, &private, ENDPOINT, "t", &key),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    assert_eq!((f.rows(&shared).await, f.rows(&private).await), (0, 0));
    f.cleanup().await;
}
on_both_databases!(a_save_racing_a_mode_switch_stores_nothing);

/// Many saves against many real address and mode changes: whatever the order,
/// what is left belongs to the connection as it ends up.
async fn concurrent_saves_and_changes_leave_only_matching_credentials(f: Fixture) {
    let id = f
        .create("Tracker", McpCredentialMode::Shared)
        .await
        .connection_id;
    let key = test_key();
    for round in 0..20 {
        let (old, new) = if round % 2 == 0 {
            (ENDPOINT, OTHER_ENDPOINT)
        } else {
            (OTHER_ENDPOINT, ENDPOINT)
        };
        let current = get_connection(&f.db, &f.admin, &id).await.unwrap();
        let (saved, moved) = tokio::join!(
            set_shared_token(&f.db, &f.admin, &id, old, "token-for-old", &key),
            update_connection(
                &f.db,
                &f.admin,
                Deployment::KyomiCloud,
                &id,
                update(&current, "Tracker", new)
            ),
        );
        moved.unwrap();
        assert!(
            saved.is_ok() || matches!(saved, Err(Error::Conflict(_))),
            "{saved:?}"
        );
        assert_eq!(f.rows(&id).await, 0, "round {round}");

        let (saved, switched) = tokio::join!(
            set_shared_token(&f.db, &f.admin, &id, new, "token", &key),
            set_mode(&f.db, &f.admin, &id, McpCredentialMode::Private),
        );
        switched.unwrap();
        assert!(
            saved.is_ok() || matches!(saved, Err(Error::Conflict(_))),
            "{saved:?}"
        );
        assert_eq!(f.rows(&id).await, 0, "round {round}");
        set_mode(&f.db, &f.admin, &id, McpCredentialMode::Shared)
            .await
            .unwrap();
    }
    f.cleanup().await;
}
on_both_databases!(concurrent_saves_and_changes_leave_only_matching_credentials);

/// The user-owned model's tables are gone: these are the only MCP tables.
async fn only_the_workspace_tables_remain(f: Fixture) {
    let sql = if f.db.is_postgres() {
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'public' AND table_name LIKE '%mcp%' ORDER BY 1"
    } else {
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE '%mcp%' ORDER BY 1"
    };
    let tables: Vec<(String,)> = db_fetch_all!(f.db, (String,), sql).unwrap();
    let tables: Vec<&str> = tables.iter().map(|t| t.0.as_str()).collect();
    assert_eq!(
        tables,
        [
            "mcp_auth_transactions",
            "mcp_connection_credentials",
            "mcp_connections"
        ]
    );
    f.cleanup().await;
}
on_both_databases!(only_the_workspace_tables_remain);

#[test]
fn transport_policy_follows_the_deployment() {
    // The policies are exercised over real sockets in kyomi-mcp-client.
    assert_eq!(
        transport_policy(Deployment::KyomiCloud),
        DeploymentPolicy::default()
    );
    assert_eq!(
        transport_policy(Deployment::SelfHosted),
        DeploymentPolicy::any_address()
    );
}
