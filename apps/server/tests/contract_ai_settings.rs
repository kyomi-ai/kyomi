// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for the Settings → AI saves (KYO-1054): the chat thinking
//! effort and the Fine-tuning row each write only their own settings, and the
//! watch view reports what a watch run would use.

use kyomi_test_harness::{cleanup_test_user, server_fn_url, setup_auth_context_with, AuthContext};
use kyomi_ui::server_fns::ai::{
    GetLlmTuning, GetWatchLlm, LlmTuningView, UpdateChatReasoningEffort, UpdateLlmFineTuning,
    WatchLlmEffective, WatchLlmView,
};
use leptos::server_fn::ServerFn;

async fn context(
    suffix: &str,
    edit: &dyn Fn(&mut kyomi_core::Config),
) -> Option<AuthContext> {
    setup_auth_context_with(
        "AI Settings Test User",
        "aisettings",
        suffix,
        &|config| {
            config.self_hosted = true;
            edit(config);
        },
        None,
    )
    .await
}

async fn call<T: ServerFn>(ctx: &AuthContext, form: &[(&str, &str)]) -> reqwest::Response {
    reqwest::Client::new()
        .post(server_fn_url::<T>(&ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .form(form)
        .send()
        .await
        .expect("server function request")
}

async fn tuning(ctx: &AuthContext) -> LlmTuningView {
    let response = call::<GetLlmTuning>(ctx, &[]).await;
    assert_eq!(response.status(), 200);
    response.json().await.expect("tuning view")
}

async fn save_effort(ctx: &AuthContext, value: &str) -> reqwest::Response {
    call::<UpdateChatReasoningEffort>(ctx, &[("reasoning_effort", value)]).await
}

async fn save_fine_tuning(ctx: &AuthContext, values: [&str; 5]) -> reqwest::Response {
    let [title_effort, watch_effort, temperature, title_temperature, watch_temperature] = values;
    call::<UpdateLlmFineTuning>(
        ctx,
        &[
            ("values[title_reasoning_effort]", title_effort),
            ("values[watch_reasoning_effort]", watch_effort),
            ("values[temperature]", temperature),
            ("values[title_temperature]", title_temperature),
            ("values[watch_temperature]", watch_temperature),
        ],
    )
    .await
}

async fn cleanup(ctx: &AuthContext, suffix: &str) {
    cleanup_test_user(&ctx.db, &format!("aisettings-test-{suffix}@contract-test.local")).await;
}

#[tokio::test]
async fn the_chat_effort_and_the_fine_tuning_saves_never_change_each_other() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(ctx) = context(&suffix, &|_| {}).await else {
        return;
    };

    assert_eq!(save_effort(&ctx, " high ").await.status(), 200);
    assert_eq!(
        save_fine_tuning(&ctx, ["low", "medium", "0.2", "0.1", "0.3"]).await.status(),
        200
    );
    let stored = tuning(&ctx).await.workspace;
    assert_eq!(stored.reasoning_effort, "high", "fine-tuning kept the chat effort");
    assert_eq!(stored.title_reasoning_effort, "low");
    assert_eq!(stored.watch_reasoning_effort, "medium");
    assert_eq!(stored.temperature, "0.2");
    assert_eq!(stored.title_temperature, "0.1");
    assert_eq!(stored.watch_temperature, "0.3");

    assert_eq!(save_effort(&ctx, "max").await.status(), 200);
    let after = tuning(&ctx).await.workspace;
    assert_eq!(after.reasoning_effort, "max");
    assert_eq!(
        kyomi_ui::server_fns::ai::LlmTuningValues {
            reasoning_effort: "high".into(),
            ..after
        },
        stored,
        "saving the effort kept the other five"
    );

    assert_eq!(save_effort(&ctx, "").await.status(), 200);
    let cleared = tuning(&ctx).await.workspace;
    assert_eq!(cleared.reasoning_effort, "");
    assert_eq!(cleared.temperature, "0.2");

    // An invalid value rejects the whole save.
    assert_ne!(
        save_fine_tuning(&ctx, ["low", "not an effort", "0.9", "", ""]).await.status(),
        200
    );
    assert_eq!(tuning(&ctx).await.workspace.temperature, "0.2");
    assert_ne!(save_effort(&ctx, "not an effort").await.status(), 200);

    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn the_watch_view_reports_what_the_instance_and_workspace_resolve_to() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(ctx) = context(&suffix, &|config| {
        config.llm_watch.model = Some("instance-watch-model".into());
        config.llm_watch.mode = Some(kyomi_core::watch_llm::WatchLlmMode::Batch);
    })
    .await
    else {
        return;
    };

    let response = call::<GetWatchLlm>(&ctx, &[]).await;
    assert_eq!(response.status(), 200);
    let view: WatchLlmView = response.json().await.expect("watch view");
    assert_eq!(
        view.effective,
        WatchLlmEffective {
            provider: None,
            model: Some("instance-watch-model".into()),
            batch: true,
        }
    );

    cleanup(&ctx, &suffix).await;
}
