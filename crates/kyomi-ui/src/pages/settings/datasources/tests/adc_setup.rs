// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1029 desktop guided setup: BigQuery ADC defaults, structured validation
//! errors, billing-project prompt and the shared datasource create form.

use super::super::{adc_billing_project_unblocks_create, bigquery_default_auth_mode};
use super::{SRC, appears_shortly_before, extract_between};

#[test]
fn personal_mode_defaults_bigquery_to_adc_and_hosted_keeps_service_account() {
    assert_eq!(bigquery_default_auth_mode(true), "adc");
    assert_eq!(bigquery_default_auth_mode(false), "service_account");
    assert!(
        SRC.contains("bigquery_default_auth_mode(personal_mode.get_untracked())"),
        "the form's initial/reset BigQuery auth mode must come from the personal-aware default"
    );
    assert!(
        !SRC.contains("signal(\"kyomi_oauth\".to_string())"),
        "kyomi_oauth is retired and must not reappear"
    );
}

#[test]
fn setup_and_settings_render_the_same_datasource_create_form() {
    let setup = include_str!("../../../setup/setup_page.rs");
    assert!(
        setup.contains("DatasourceCreateForm"),
        "the setup Data item must render the shared datasource create form"
    );
    let form = extract_between(
        SRC,
        "pub fn DatasourceCreateForm(",
        "pub fn DatasourceModal(",
    );
    assert!(
        form.contains("embedded=true") && form.contains("<DatasourceModal"),
        "DatasourceCreateForm must render the one DatasourceModal component inline"
    );
    assert!(
        SRC.contains("inline=embedded"),
        "the shared form must render Modal inline when embedded"
    );
    assert_eq!(
        SRC.matches("pub fn DatasourceModal(").count(),
        1,
        "there must be one datasource create form definition only"
    );
}

#[test]
fn local_flow_hides_sample_data_and_uses_structured_adc_failure_state() {
    assert!(
        appears_shortly_before(SRC, "!personal_mode.get()", "sample_available.get()", 400),
        "the local/personal flow must gate out the sample-availability tile"
    );
    assert!(
        SRC.contains("result.missing_billing_project")
            && SRC.contains("result.network_unreachable")
            && SRC.contains("result.suggested_command"),
        "ADC failure rendering must use the server's structured flags, not re-parse messages"
    );
    assert!(
        SRC.contains("https://cloud.google.com/sdk/docs/install")
            && SRC.contains("Try again")
            && SRC.contains("<CopyButton"),
        "the ADC failure state must offer Try again, the gcloud install link and copyable command"
    );
    assert!(
        SRC.contains("Couldn't list projects: {reason}")
            && SRC.contains("set_bq_projects.set(opts)"),
        "the failure arm must populate discovered projects when listing works"
    );
    assert!(
        !SRC.contains("adc_failure_is_network")
            && !SRC.contains("is_missing_billing_project_message"),
        "network/billing classification belongs to the server, not client message parsers"
    );
}

#[test]
fn giving_a_billing_project_after_the_adc_prompt_allows_create() {
    assert!(adc_billing_project_unblocks_create("adc", true, "my-project"));
    assert!(!adc_billing_project_unblocks_create("adc", true, "  "));
    assert!(!adc_billing_project_unblocks_create(
        "adc",
        false,
        "my-project"
    ));
    assert!(!adc_billing_project_unblocks_create(
        "service_account",
        true,
        "my-project"
    ));
    let derive_body = extract_between(
        SRC,
        "let connection_step_satisfied: Signal<bool> = Signal::derive(move || {",
        "});",
    );
    assert!(
        derive_body.contains("adc_billing_project_unblocks_create("),
        "the create gate must call the ADC billing rule: {derive_body:?}"
    );
    assert!(
        derive_body.contains("test_result.get().map(|r| r.success).unwrap_or(false)"),
        "the create gate must still use the successful connection-test flag"
    );
}

#[test]
fn setup_form_gets_personal_mode_explicitly_and_invalidates_the_datasource_cache() {
    let setup = include_str!("../../../setup/setup_page.rs");
    assert!(
        setup.contains("DatasourceCreateForm personal_mode=personal_mode"),
        "the /setup form must pass personal mode explicitly instead of waiting on UserContext"
    );
    assert!(
        setup.contains("query_cache.try_invalidate(\"datasources\")"),
        "creating a datasource from /setup must invalidate the shared datasources query cache"
    );
    let layout = include_str!("../../../../components/layout.rs");
    assert!(
        layout.contains("provide_context(user_info)")
            && SRC.contains("personal_mode_override")
            && SRC.contains("sidebar_user_resource"),
        "Settings' shared form must resolve personal mode from the loaded sidebar user when no override is passed"
    );
    assert!(
        layout.contains("resolve_home_target(&cfg)")
            && !layout.contains("resolve_redirect_target(&cfg)"),
        "the sidebar logo link must honor the setup redirect like HomePage"
    );
    assert!(
        layout.contains("ws.subscribe(\"chat_complete\"")
            && layout.contains("refresh_user_info.try_update"),
        "a background chat completion must re-derive the sidebar setup entry"
    );
}

#[test]
fn chat_try_it_marker_is_consumed_for_only_the_starter_message() {
    let chat = include_str!("../../../chat/chat_page.rs");
    assert!(
        chat.contains("let setup_try = setup_try_for_send.try_get_untracked().unwrap_or(false);")
            && chat.contains("set_setup_try_chat.try_set(false)"),
        "the Try-it marker must be read and cleared when the starter message is dispatched"
    );
    assert!(
        !chat.contains("setup_try_for_send.get_untracked()"),
        "later messages in the same mounted ChatPage must not carry setup_try"
    );
}
