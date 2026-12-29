// SPDX-License-Identifier: AGPL-3.0-or-later

//! Stripe.js interop for embedded checkout (browser only).
//!
//! Stripe's script is added to the page by [`mount_embedded_checkout`], the
//! first time a payment form opens, and never before: a person who does not
//! pay never connects to Stripe.

use std::cell::RefCell;
use std::rc::Rc;

use futures_util::lock::Mutex;
use js_sys::{Function, Object, Promise, Reflect};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

const STRIPE_JS_URL: &str = "https://js.stripe.com/v3/";

thread_local! {
    /// The one load of Stripe.js in progress or finished. A failed load
    /// clears it (and removes its tag), so the next attempt fetches again.
    static STRIPE_JS: RefCell<Option<Promise>> = const { RefCell::new(None) };
    /// Stripe allows one embedded checkout at a time, so creating one
    /// waits until an abandoned attempt has been destroyed.
    static CREATING: Rc<Mutex<()>> = Rc::new(Mutex::new(()));
}

/// Stripe's script defines `window.Stripe`. A blocker or proxy can answer for
/// it with something else, which still fires `load`.
fn stripe_is_defined() -> bool {
    web_sys::window()
        .and_then(|window| Reflect::get(&window, &"Stripe".into()).ok())
        .is_some_and(|stripe| stripe.is_function())
}

/// Forget a load that did not give us Stripe, so the next attempt fetches again.
fn discard_load(script: &web_sys::Element, reject: &Function) {
    script.remove();
    STRIPE_JS.with(|load| load.borrow_mut().take());
    let _ = reject.call0(&JsValue::NULL);
}

fn append_stripe_js() -> Result<Promise, JsValue> {
    let document = web_sys::window()
        .and_then(|w| w.document())
        .ok_or_else(|| JsValue::from_str("No document"))?;
    let head = document
        .query_selector("head")?
        .ok_or_else(|| JsValue::from_str("No document head"))?;
    let script = document.create_element("script")?;
    script.set_attribute("src", STRIPE_JS_URL)?;

    let mut append_error = None;
    let promise = Promise::new(&mut |resolve, reject| {
        let loaded = script.clone();
        let rejected = reject.clone();
        let on_load = Closure::once_into_js(move || {
            if stripe_is_defined() {
                let _ = resolve.call0(&JsValue::NULL);
            } else {
                discard_load(&loaded, &rejected);
            }
        });
        let failed = script.clone();
        let on_error = Closure::once_into_js(move || discard_load(&failed, &reject));
        let attached = Reflect::set(&script, &"onload".into(), &on_load)
            .and_then(|_| Reflect::set(&script, &"onerror".into(), &on_error))
            .and_then(|_| head.append_child(&script));
        if let Err(e) = attached {
            append_error = Some(e);
        }
    });
    match append_error {
        Some(e) => Err(e),
        None => Ok(promise),
    }
}

/// Add Stripe.js to the page unless it is already there, and wait for it.
async fn load_stripe_js() -> Result<(), String> {
    let unavailable = || {
        "Couldn't load the payment form. Check your connection or any content \
         blocker, then try again."
            .to_string()
    };
    let promise = STRIPE_JS.with(|load| {
        let mut load = load.borrow_mut();
        if let Some(promise) = load.as_ref() {
            return Ok(promise.clone());
        }
        let promise = append_stripe_js().map_err(|_| unavailable())?;
        *load = Some(promise.clone());
        Ok::<_, String>(promise)
    })?;
    JsFuture::from(promise).await.map(|_| ()).map_err(|_| unavailable())
}

/// Handle to an active embedded checkout instance.
/// Call `destroy()` to unmount the Stripe form and clean up.
pub struct EmbeddedCheckoutHandle {
    instance: JsValue,
}

impl EmbeddedCheckoutHandle {
    /// Unmount the embedded checkout form and release resources.
    pub fn destroy(&self) {
        if let Ok(destroy_fn) = Reflect::get(&self.instance, &"destroy".into())
            && let Ok(func) = destroy_fn.dyn_into::<Function>() {
                let _ = func.call0(&self.instance);
            }
    }
}

impl Drop for EmbeddedCheckoutHandle {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// Load Stripe.js if needed, then mount an embedded checkout form.
///
/// - `publishable_key`: Stripe publishable key (pk_test_ or pk_live_)
/// - `client_secret`: From the embedded checkout session
/// - `mount_point`: The element the form is mounted into
/// - `abandoned`: Set when the form was closed; nothing is then mounted
///   and `Ok(None)` is returned
/// - `on_complete`: Called when the user completes checkout
///
/// Returns a handle that must be kept alive. Dropping it destroys the form.
pub async fn mount_embedded_checkout(
    publishable_key: &str,
    client_secret: &str,
    mount_point: &web_sys::HtmlElement,
    abandoned: &std::cell::Cell<bool>,
    on_complete: impl Fn() + 'static,
) -> Result<Option<EmbeddedCheckoutHandle>, String> {
    load_stripe_js().await?;
    let creating = CREATING.with(Rc::clone);
    let _creating = creating.lock().await;
    if abandoned.get() {
        return Ok(None);
    }

    let window = web_sys::window().ok_or("No window object")?;

    // Get the Stripe constructor from window.Stripe
    let stripe_fn = Reflect::get(&window, &"Stripe".into())
        .map_err(|_| "Stripe.js did not load")?
        .dyn_into::<Function>()
        .map_err(|_| "window.Stripe is not a function")?;

    // Create Stripe instance: Stripe(publishableKey)
    let stripe = stripe_fn
        .call1(&JsValue::NULL, &publishable_key.into())
        .map_err(|e| format!("Failed to initialize Stripe: {e:?}"))?;

    // Build options: { fetchClientSecret, onComplete }
    // Stripe requires fetchClientSecret as a callback that returns the secret.
    let options = Object::new();

    let secret = client_secret.to_string();
    let fetch_secret_closure = Closure::wrap(Box::new(move || {
        let secret = secret.clone();
        Promise::resolve(&JsValue::from_str(&secret))
    }) as Box<dyn Fn() -> Promise>);
    Reflect::set(
        &options,
        &"fetchClientSecret".into(),
        fetch_secret_closure.as_ref().unchecked_ref(),
    )
    .map_err(|_| "Failed to set fetchClientSecret")?;
    fetch_secret_closure.forget();

    let on_complete_closure = Closure::wrap(Box::new(on_complete) as Box<dyn Fn()>);
    Reflect::set(
        &options,
        &"onComplete".into(),
        on_complete_closure.as_ref().unchecked_ref(),
    )
    .map_err(|_| "Failed to set onComplete")?;
    on_complete_closure.forget();

    // stripe.initEmbeddedCheckout({ fetchClientSecret, onComplete })
    let init_fn = Reflect::get(&stripe, &"initEmbeddedCheckout".into())
        .map_err(|_| "Stripe object missing initEmbeddedCheckout method")?
        .dyn_into::<Function>()
        .map_err(|_| "initEmbeddedCheckout is not a function")?;

    let promise = init_fn
        .call1(&stripe, &options)
        .map_err(|e| format!("initEmbeddedCheckout failed: {e:?}"))?;

    let checkout = JsFuture::from(Promise::from(promise))
        .await
        .map_err(|e| format!("initEmbeddedCheckout rejected: {e:?}"))?;

    let handle = EmbeddedCheckoutHandle { instance: checkout };
    // Dropping the handle destroys the instance, still under the lock.
    if abandoned.get() {
        return Ok(None);
    }

    // Mount the checkout form into the DOM
    let mount_fn = Reflect::get(&handle.instance, &"mount".into())
        .map_err(|_| "Checkout object missing mount method")?
        .dyn_into::<Function>()
        .map_err(|_| "mount is not a function")?;

    mount_fn
        .call1(&handle.instance, mount_point)
        .map_err(|e| format!("mount failed: {e:?}"))?;

    Ok(Some(handle))
}
