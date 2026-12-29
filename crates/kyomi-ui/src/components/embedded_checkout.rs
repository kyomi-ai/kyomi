// SPDX-License-Identifier: AGPL-3.0-or-later

//! The body of a payment dialog: Stripe's embedded checkout form, loaded when
//! the dialog opens, with a message and "Try again" when it cannot be shown.
//! Shared by the billing settings page and the billing paywall.

use leptos::prelude::*;

use crate::components::{Alert, AlertDescription, AlertVariant, Button, ButtonVariant, Spinner};

/// Mounts the checkout form for `client_secret`. Unmounting the component
/// (closing the dialog) destroys the form, including one still loading.
#[component]
pub fn EmbeddedCheckout(client_secret: String, on_complete: Callback<()>) -> impl IntoView {
    let mount_point = NodeRef::<leptos::html::Div>::new();
    let (loading, set_loading) = signal(true);
    let (failure, set_failure) = signal(Option::<String>::None);
    let (attempt, set_attempt) = signal(0u32);

    #[cfg(target_arch = "wasm32")]
    {
        let handle: StoredValue<
            Option<send_wrapper::SendWrapper<crate::utils::stripe::EmbeddedCheckoutHandle>>,
        > = StoredValue::new(None);
        Effect::new(move || {
            attempt.track();
            let Some(element) = mount_point.get() else {
                return;
            };
            set_loading.set(true);
            set_failure.set(None);

            let abandoned = std::rc::Rc::new(std::cell::Cell::new(false));
            let flag = send_wrapper::SendWrapper::new(std::rc::Rc::clone(&abandoned));
            on_cleanup(move || flag.set(true));

            let client_secret = client_secret.clone();
            leptos::task::spawn_local(async move {
                let result = async {
                    let publishable_key =
                        match crate::server_fns::billing::get_stripe_publishable_key().await {
                            Ok(Some(key)) => key,
                            Ok(None) => return Err("Stripe is not configured.".to_string()),
                            Err(e) => return Err(format!("Failed to load Stripe config: {e}")),
                        };
                    crate::utils::stripe::mount_embedded_checkout(
                        &publishable_key,
                        &client_secret,
                        &element,
                        &abandoned,
                        move || on_complete.run(()),
                    )
                    .await
                }
                .await;
                // The dialog was closed while loading: nothing left to update.
                if abandoned.get() {
                    return;
                }
                set_loading.try_set(false);
                match result {
                    Ok(Some(mounted)) => {
                        handle.try_set_value(Some(send_wrapper::SendWrapper::new(mounted)));
                    }
                    Ok(None) => {}
                    Err(message) => {
                        set_failure.try_set(Some(message));
                    }
                }
            });
        });
    }
    // Server rendering never shows a payment dialog.
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (client_secret, on_complete, attempt, set_loading, set_failure);

    view! {
        <div class="min-h-[400px]">
            {move || failure.get().map(|message| view! {
                <Alert variant=AlertVariant::Error>
                    <AlertDescription>
                        <div class="space-y-3">
                            <p>{message}</p>
                            <Button
                                variant=ButtonVariant::Outline
                                on:click=move |_| set_attempt.update(|n| *n += 1)
                            >
                                "Try again"
                            </Button>
                        </div>
                    </AlertDescription>
                </Alert>
            })}
            {move || loading.get().then(|| view! {
                <div class="flex justify-center p-8">
                    <Spinner/>
                </div>
            })}
            <div node_ref=mount_point/>
        </div>
    }
}
