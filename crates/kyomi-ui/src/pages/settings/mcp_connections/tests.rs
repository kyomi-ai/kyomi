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

/// Where a person's sign-in to a connection stands.
#[derive(Clone, Copy, Debug)]
enum SignIn {
    Missing,
    Working,
    Expired,
}

const SIGN_INS: [SignIn; 3] = [SignIn::Missing, SignIn::Working, SignIn::Expired];

fn with_sign_in(
    auth_kind: McpAuthKind,
    credential_mode: McpCredentialMode,
    sign_in: SignIn,
) -> McpSettingsConnection {
    McpSettingsConnection {
        needs_sign_in_again: matches!(sign_in, SignIn::Expired),
        ..connection(
            auth_kind,
            credential_mode,
            matches!(sign_in, SignIn::Working),
        )
    }
}

fn row(connection: &McpSettingsConnection, can_manage: bool, linked: bool) -> Vec<&'static str> {
    row_actions(connection, can_manage, linked)
        .into_iter()
        .map(|(_, label)| label)
        .collect()
}

fn dialog(connection: &McpSettingsConnection, can_manage: bool) -> Vec<&'static str> {
    dialog_actions(connection, can_manage)
        .into_iter()
        .map(|(_, label)| label)
        .collect()
}

/// Every kind of connection, sign-in state and person: what the row and the
/// dialog offer. A row's sign-in is for one that needs it, and `linked` adds it
/// for a person who followed a link to the connection.
#[test]
fn each_person_is_offered_what_they_may_do() {
    use McpAuthKind::{Bearer, Oauth};
    use McpCredentialMode::{Private, Shared};
    for credential_mode in [Shared, Private] {
        for can_manage in [false, true] {
            let may_sign_in = credential_mode == Private || can_manage;
            let manage: &[&str] = if can_manage { &["Delete"] } else { &[] };
            let with = |sign_in: Option<&'static str>| {
                let mut all: Vec<&str> = sign_in.into_iter().collect();
                all.push("Settings");
                all.extend(manage);
                all
            };
            for sign_in in SIGN_INS {
                let none = with_sign_in(McpAuthKind::None, credential_mode, SignIn::Working);
                for linked in [false, true] {
                    assert_eq!(row(&none, can_manage, linked), with(None));
                }
                assert_eq!(dialog(&none, can_manage), Vec::<&str>::new());

                for (auth_kind, first, again) in [
                    (Oauth, "Sign in", "Sign in again"),
                    (Bearer, "Enter token", "Replace token"),
                ] {
                    let connection = with_sign_in(auth_kind, credential_mode, sign_in);
                    let stored = !matches!(sign_in, SignIn::Missing);
                    let working = matches!(sign_in, SignIn::Working);
                    let on_row = (may_sign_in && !working).then_some(first);
                    let when_linked = may_sign_in.then_some(if stored { again } else { first });
                    let case = format!(
                        "{auth_kind:?} {credential_mode:?} {sign_in:?} manage={can_manage}"
                    );
                    assert_eq!(row(&connection, can_manage, false), with(on_row), "{case}");
                    assert_eq!(
                        row(&connection, can_manage, true),
                        with(when_linked),
                        "{case}"
                    );

                    let mut in_dialog = Vec::new();
                    if may_sign_in {
                        in_dialog.push(if stored { again } else { first });
                    }
                    if stored && credential_mode == Private {
                        in_dialog.push("Sign out");
                    }
                    assert_eq!(dialog(&connection, can_manage), in_dialog, "{case}");
                }
            }
        }
    }
}

#[test]
fn a_missing_or_expired_sign_in_stands_out() {
    for (sign_in, label, summary, warns) in [
        (
            SignIn::Missing,
            "Not signed in",
            "You are not signed in",
            true,
        ),
        (SignIn::Working, "Signed in", "You are signed in", false),
        (
            SignIn::Expired,
            "Sign-in expired",
            "Your sign-in has expired",
            true,
        ),
    ] {
        let private = with_sign_in(McpAuthKind::Oauth, McpCredentialMode::Private, sign_in);
        assert_eq!(status_label(&private), label);
        assert_eq!(sign_in_summary(&private), summary);
        assert_eq!(status_variant(&private) == BadgeVariant::Warning, warns);
    }
    for (sign_in, summary) in [
        (SignIn::Missing, "No shared sign-in is set"),
        (SignIn::Working, "The shared sign-in is set"),
        (SignIn::Expired, "The shared sign-in has expired"),
    ] {
        let shared = with_sign_in(McpAuthKind::Bearer, McpCredentialMode::Shared, sign_in);
        assert_eq!(sign_in_summary(&shared), summary);
    }
    let open = connection(McpAuthKind::None, McpCredentialMode::Shared, true);
    assert_eq!(status_label(&open), "No sign-in needed");
    assert!(status_variant(&open) == BadgeVariant::Secondary);
}

/// Sign in and Test use the saved settings, so they wait for a save.
#[test]
fn only_an_unsaved_address_authentication_or_mode_holds_back_sign_in_and_test() {
    let saved = McpConnectionSettings {
        endpoint: "https://tracker.example/mcp".to_string(),
        auth_kind: McpAuthKind::Oauth,
        credential_mode: McpCredentialMode::Private,
    };
    let unsaved = |endpoint: &str, auth: &str, mode: &str| {
        clears_sign_ins(&saved, &form_settings(endpoint, auth, mode))
    };
    assert!(!unsaved(&saved.endpoint, "oauth", "private"));
    assert!(!unsaved(
        " https://tracker.example/mcp ",
        "oauth",
        "private"
    ));
    assert!(unsaved("https://other.example/mcp", "oauth", "private"));
    assert!(unsaved(&saved.endpoint, "bearer", "private"));
    assert!(unsaved(&saved.endpoint, "oauth", "shared"));
    assert!(unsaved(&saved.endpoint, "none", "private"));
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
fn row_html(connection: McpSettingsConnection, can_manage: bool, highlighted: bool) -> String {
    row_html_while(connection, can_manage, highlighted, false)
}

#[cfg(feature = "ssr")]
fn row_html_while(
    connection: McpSettingsConnection,
    can_manage: bool,
    highlighted: bool,
    deleting: bool,
) -> String {
    let owner = Owner::new();
    owner.set();
    view! {
        <ConnectionRow
            connection=connection
            can_manage=can_manage
            highlighted=highlighted
            waiting=Signal::derive(|| false)
            deleting=Signal::derive(move || deleting)
            on_action=Callback::new(|_| {})
        />
    }
    .to_html()
}

#[cfg(feature = "ssr")]
fn access_html(
    connection: McpSettingsConnection,
    can_manage: bool,
    unsaved: bool,
    result: Option<McpTestOutcome>,
) -> String {
    let owner = Owner::new();
    owner.set();
    view! {
        <ConnectionAccess
            connection=Signal::derive(move || connection.clone())
            can_manage=can_manage
            unsaved=Signal::derive(move || unsaved)
            result=Signal::derive(move || result.clone())
            testing=Signal::derive(|| false)
            waiting=Signal::derive(|| false)
            on_action=Callback::new(|_| {})
        />
    }
    .to_html()
}

#[cfg(feature = "ssr")]
fn dialog_html(connection: Option<McpSettingsConnection>, can_manage: bool) -> String {
    let owner = Owner::new();
    owner.set();
    let live = connection.clone();
    view! {
        <ConnectionDialog
            target=connection
            can_manage=can_manage
            live=Signal::derive(move || live.clone())
            result=Signal::derive(|| None)
            testing=Signal::derive(|| false)
            waiting=Signal::derive(|| false)
            confirming=Signal::derive(|| false)
            on_action=Callback::new(|_| {})
            on_close=Callback::new(|()| {})
            on_saved=Callback::new(|_| {})
            opening=1
        />
    }
    .to_html()
}

/// The opening tag of each `<button>`, with what it says.
#[cfg(feature = "ssr")]
fn buttons(html: &str) -> Vec<&str> {
    html.split("<button")
        .skip(1)
        .map(|rest| rest.split("</button>").next().unwrap_or(rest))
        .collect()
}

#[cfg(feature = "ssr")]
fn button_saying<'a>(html: &'a str, words: &str) -> &'a str {
    buttons(html)
        .into_iter()
        .find(|button| button.contains(words))
        .unwrap_or_else(|| panic!("no button says {words:?}: {html}"))
}

#[cfg(feature = "ssr")]
fn is_disabled(button: &str) -> bool {
    let tag = button.split('>').next().unwrap_or(button);
    tag.contains(" disabled ") || tag.ends_with(" disabled")
}

#[cfg(feature = "ssr")]
#[test]
fn a_row_being_deleted_holds_back_its_delete_button() {
    let delete = |html: &str| {
        buttons(html)
            .into_iter()
            .find(|button| button.contains("aria-label=\"Delete "))
            .map(|button| (is_disabled(button), button.contains("animate-spin")))
    };
    let oauth = connection(McpAuthKind::Oauth, McpCredentialMode::Private, false);
    let idle = row_html(oauth.clone(), true, false);
    assert_eq!(delete(&idle), Some((false, false)), "{idle}");
    let busy = row_html_while(oauth, true, false, true);
    assert_eq!(delete(&busy), Some((true, true)), "{busy}");
}

#[cfg(feature = "ssr")]
#[test]
fn a_row_shows_its_mode_status_and_named_buttons() {
    let html = row_html(
        connection(McpAuthKind::Oauth, McpCredentialMode::Private, false),
        true,
        false,
    );
    for expected in ["Private", "Not signed in", "https://tracker.example/mcp"] {
        assert!(html.contains(expected), "{expected}: {html}");
    }
    button_saying(&html, "Sign in");
    // Read out on a phone, where only the gear shows.
    assert!(button_saying(&html, "Settings").contains("sr-only sm:not-sr-only"));
    assert!(html.contains(r#"aria-label="Delete Tracker""#), "{html}");
    assert!(!html.contains("Test"), "{html}");

    let member = row_html(
        connection(McpAuthKind::Oauth, McpCredentialMode::Shared, false),
        false,
        false,
    );
    assert!(
        member.contains("An admin must sign in to tracker"),
        "{member}"
    );
    assert_eq!(buttons(&member).len(), 1, "{member}");
}

#[cfg(feature = "ssr")]
#[test]
fn the_dialog_signs_in_and_tests_and_waits_for_unsaved_settings() {
    let connection = || connection(McpAuthKind::Bearer, McpCredentialMode::Private, true);
    let html = access_html(connection(), false, false, Some(McpTestOutcome::Tools(3)));
    for expected in ["You are signed in", "3 tools available"] {
        assert!(html.contains(expected), "{expected}: {html}");
    }
    for words in ["Replace token", "Sign out", "Test connection"] {
        assert!(!is_disabled(button_saying(&html, words)), "{words}: {html}");
    }
    assert!(!html.contains("Save your changes first"), "{html}");

    let unsaved = access_html(connection(), true, true, None);
    for words in ["Replace token", "Test connection"] {
        assert!(
            is_disabled(button_saying(&unsaved, words)),
            "{words}: {unsaved}"
        );
    }
    assert!(
        !is_disabled(button_saying(&unsaved, "Sign out")),
        "{unsaved}"
    );
    assert!(unsaved.contains("Save your changes first"), "{unsaved}");

    let open = access_html(
        self::connection(McpAuthKind::None, McpCredentialMode::Shared, true),
        false,
        false,
        None,
    );
    assert_eq!(buttons(&open).len(), 1, "{open}");
    button_saying(&open, "Test connection");
}

#[cfg(feature = "ssr")]
#[test]
fn the_dialog_is_read_only_for_someone_who_cannot_manage() {
    let connection = || connection(McpAuthKind::Oauth, McpCredentialMode::Private, true);
    let member = dialog_html(Some(connection()), false);
    for expected in [
        "Name in charts",
        "tracker",
        "Close",
        "Test connection",
        "Sign out",
    ] {
        assert!(member.contains(expected), "{expected}: {member}");
    }
    assert!(!member.contains("Save"), "{member}");
    let inputs: Vec<&str> = member.split("<input").skip(1).collect();
    assert_eq!(inputs.len(), 2, "{member}");
    for input in inputs {
        assert!(is_disabled(input), "{input}");
    }
    for select in ["Sign in</span>", "Private: each person signs in"] {
        assert!(
            is_disabled(button_saying(&member, select)),
            "{select}: {member}"
        );
    }

    let admin = dialog_html(Some(connection()), true);
    for expected in ["Cancel", "Save"] {
        button_saying(&admin, expected);
    }
    for input in admin.split("<input").skip(1) {
        assert!(!is_disabled(input), "{input}");
    }

    let add = dialog_html(None, true);
    assert!(add.contains("Add MCP connection"), "{add}");
    assert!(!add.contains("Test connection"), "{add}");
    assert!(!add.contains("Name in charts"), "{add}");
}

/// Names and errors come from other people and other servers.
#[cfg(feature = "ssr")]
#[test]
fn text_from_elsewhere_is_escaped() {
    let hostile = "<img src=x onerror=alert(1)>";
    let hostile_connection = McpSettingsConnection {
        name: hostile.to_string(),
        endpoint: hostile.to_string(),
        ..connection(McpAuthKind::None, McpCredentialMode::Shared, true)
    };
    for html in [
        row_html(hostile_connection.clone(), true, false),
        access_html(
            hostile_connection.clone(),
            true,
            false,
            Some(McpTestOutcome::Failed(hostile.to_string())),
        ),
        dialog_html(Some(hostile_connection), true),
    ] {
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("&lt;img"), "{html}");
    }
}
