// SPDX-License-Identifier: AGPL-3.0-or-later

//! Bindings to `push.js`, this browser's end of watch alert push
//! notifications (service worker, subscription and the server's record).

use wasm_bindgen::prelude::*;

#[wasm_bindgen(module = "/src/utils/push.js")]
extern "C" {
    /// `"ok"`, `"insecure"`, `"ios-needs-install"` or `"unsupported"`.
    #[wasm_bindgen(js_name = pushSupport)]
    pub fn push_support() -> String;

    /// Bring this browser's subscription into line with the signed-in person.
    #[wasm_bindgen(catch, js_name = syncThisDevice)]
    pub async fn sync_this_device() -> Result<(), JsValue>;

    /// `"granted"`, `"denied"` or `"default"`.
    pub fn permission() -> String;

    /// This browser's record on the server and any dropped ones, as JSON.
    #[wasm_bindgen(catch, js_name = thisDevice)]
    pub async fn this_device(public_key: &str) -> Result<JsValue, JsValue>;

    /// The settings card's state, as JSON.
    #[wasm_bindgen(catch, js_name = loadState)]
    pub async fn load_state() -> Result<JsValue, JsValue>;

    #[wasm_bindgen(catch)]
    pub async fn enable(public_key: &str) -> Result<(), JsValue>;

    #[wasm_bindgen(catch)]
    pub async fn disable() -> Result<(), JsValue>;

    #[wasm_bindgen(catch, js_name = removeDevice)]
    pub async fn remove_device(id: i32, this_device: bool) -> Result<(), JsValue>;

    /// Unsubscribe this browser before signing out.
    #[wasm_bindgen(catch, js_name = forgetThisDevice)]
    pub async fn forget_this_device() -> Result<(), JsValue>;
}

/// The text of a rejected promise from `push.js`.
pub fn error_message(error: &JsValue) -> String {
    error
        .dyn_ref::<js_sys::Error>()
        .map(|e| String::from(e.message()))
        .unwrap_or_else(|| format!("{error:?}"))
}

/// Unsubscribe this browser as part of signing out, before or after the server
/// call. A failure here never stops the sign-out: the server removes the
/// session's devices itself.
pub async fn forget_before_sign_out() {
    // The browser's promises are not `Send`, which `Action` futures must be;
    // WASM has one thread, so wrapping is sound.
    if let Err(error) = send_wrapper::SendWrapper::new(forget_this_device()).await {
        leptos::logging::warn!("Could not unsubscribe this browser: {}", error_message(&error));
    }
}
