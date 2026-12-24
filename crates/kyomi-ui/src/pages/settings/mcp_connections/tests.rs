// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

fn connection(
    auth_kind: McpAuthKind,
    credential_mode: McpCredentialMode,
    signed_in: bool,
) -> McpSettingsConnection {
    McpSettingsConnection {
        connection_id: "c1".to_string(),
        name: "Tracker".to_string(),
        slug: "tracker".to_string(),
        endpoint: "https://tracker.example/mcp".to_string(),
        auth_kind,
        credential_mode,
        signed_in,
        needs_sign_in_again: false,
    }
}

fn labels(connection: &McpSettingsConnection, can_manage: bool) -> Vec<&'static str> {
    row_actions(connection, can_manage)
        .into_iter()
        .map(|(_, label)| label)
        .collect()
}

#[test]
fn a_member_signs_themselves_in_and_out_of_a_private_connection() {
    let oauth = |signed_in| connection(McpAuthKind::Oauth, McpCredentialMode::Private, signed_in);
    assert_eq!(labels(&oauth(false), false), ["Sign in", "Test"]);
    assert_eq!(
        labels(&oauth(true), false),
        ["Sign in again", "Sign out", "Test"]
    );
    let token = |signed_in| connection(McpAuthKind::Bearer, McpCredentialMode::Private, signed_in);
    assert_eq!(labels(&token(false), false), ["Enter token", "Test"]);
    assert_eq!(
        labels(&token(true), false),
        ["Replace token", "Sign out", "Test"]
    );
}

#[test]
fn a_member_can_only_test_a_shared_connection() {
    for auth_kind in [McpAuthKind::None, McpAuthKind::Bearer, McpAuthKind::Oauth] {
        for signed_in in [false, true] {
            let shared = connection(auth_kind, McpCredentialMode::Shared, signed_in);
            assert_eq!(labels(&shared, false), ["Test"]);
        }
    }
}

#[test]
fn an_admin_sets_the_shared_sign_in_and_cannot_sign_it_out() {
    let shared = connection(McpAuthKind::Bearer, McpCredentialMode::Shared, true);
    assert_eq!(
        labels(&shared, true),
        ["Replace token", "Test", "Edit", "Delete"]
    );
    let shared = connection(McpAuthKind::Oauth, McpCredentialMode::Shared, false);
    assert_eq!(labels(&shared, true), ["Sign in", "Test", "Edit", "Delete"]);
    let open = connection(McpAuthKind::None, McpCredentialMode::Shared, true);
    assert_eq!(labels(&open, true), ["Test", "Edit", "Delete"]);
}

#[test]
fn an_expired_sign_in_can_be_redone_or_removed() {
    let expired = McpSettingsConnection {
        needs_sign_in_again: true,
        ..connection(McpAuthKind::Oauth, McpCredentialMode::Private, false)
    };
    assert_eq!(status_label(&expired), "Sign-in expired");
    assert_eq!(
        labels(&expired, false),
        ["Sign in again", "Sign out", "Test"]
    );
}

#[test]
fn only_a_member_waiting_on_a_shared_sign_in_is_told_to_ask_an_admin() {
    let shared = connection(McpAuthKind::Oauth, McpCredentialMode::Shared, false);
    assert_eq!(
        waiting_for_admin(&shared, false).as_deref(),
        Some("An admin must sign in to tracker")
    );
    assert_eq!(waiting_for_admin(&shared, true), None);
    let private = connection(McpAuthKind::Oauth, McpCredentialMode::Private, false);
    assert_eq!(waiting_for_admin(&private, false), None);
}

#[test]
fn only_a_change_of_address_authentication_or_mode_clears_sign_ins() {
    let loaded = McpConnectionSettings {
        endpoint: "https://tracker.example/mcp".to_string(),
        auth_kind: McpAuthKind::Oauth,
        credential_mode: McpCredentialMode::Shared,
    };
    assert!(!clears_sign_ins(&loaded, &loaded));
    let spaced = McpConnectionSettings {
        endpoint: format!(" {} ", loaded.endpoint),
        ..loaded.clone()
    };
    assert!(!clears_sign_ins(&loaded, &spaced));
    for changed in [
        McpConnectionSettings {
            endpoint: "https://other.example/mcp".to_string(),
            ..loaded.clone()
        },
        McpConnectionSettings {
            auth_kind: McpAuthKind::Bearer,
            ..loaded.clone()
        },
        McpConnectionSettings {
            credential_mode: McpCredentialMode::Private,
            ..loaded.clone()
        },
    ] {
        assert!(clears_sign_ins(&loaded, &changed), "{changed:?}");
    }
}

#[test]
fn a_test_answer_counts_only_for_the_run_still_wanted() {
    let mut tests = Tests::default();
    let first = tests.start("c1");
    assert!(tests.running("c1"));
    // The sign-in changed while the server was still being asked.
    tests.forget("c1");
    tests.finish("c1", first, McpTestOutcome::Tools(1));
    assert!(!tests.running("c1"));
    assert_eq!(tests.outcome("c1"), None);
    // A second run is not answered by the first.
    let first = tests.start("c1");
    let second = tests.start("c1");
    tests.finish("c1", first, McpTestOutcome::Tools(1));
    assert!(tests.running("c1"));
    tests.finish("c1", second, McpTestOutcome::Tools(2));
    assert_eq!(tests.outcome("c1"), Some(McpTestOutcome::Tools(2)));
    assert!(!tests.running("c1"));
}

#[cfg(feature = "ssr")]
fn row_html(
    connection: McpSettingsConnection,
    can_manage: bool,
    result: Option<McpTestOutcome>,
) -> String {
    let owner = Owner::new();
    owner.set();
    view! {
        <ConnectionRow
            connection=connection
            can_manage=can_manage
            highlighted=false
            result=Signal::derive(move || result.clone())
            testing=Signal::derive(|| false)
            waiting=Signal::derive(|| false)
            on_action=Callback::new(|_| {})
        />
    }
    .to_html()
}

#[cfg(feature = "ssr")]
#[test]
fn a_row_shows_its_mode_status_and_actions() {
    let html = row_html(
        connection(McpAuthKind::Oauth, McpCredentialMode::Private, false),
        false,
        Some(McpTestOutcome::Tools(3)),
    );
    for expected in [
        "Private",
        "Not signed in",
        "Sign in",
        "Test",
        "3 tools available",
    ] {
        assert!(html.contains(expected), "{expected}: {html}");
    }
    assert!(!html.contains("Delete"), "{html}");
}

/// Names and errors come from other people and other servers.
#[cfg(feature = "ssr")]
#[test]
fn text_from_elsewhere_is_escaped() {
    let hostile = "<img src=x onerror=alert(1)>";
    let html = row_html(
        McpSettingsConnection {
            name: hostile.to_string(),
            endpoint: hostile.to_string(),
            ..connection(McpAuthKind::None, McpCredentialMode::Shared, true)
        },
        true,
        Some(McpTestOutcome::Failed(hostile.to_string())),
    );
    assert!(!html.contains("<img"), "{html}");
    assert!(html.contains("&lt;img"), "{html}");
}
