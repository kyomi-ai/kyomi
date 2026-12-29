// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the Profile page needs about push notifications before it draws the
//! card, so nothing moves once it is on screen (KYO-1058). Changes go through
//! the REST routes in `apps/server/src/routes/push.rs`, which `push.js` and
//! the service worker call.

use leptos::prelude::*;
use serde::{Deserialize, Serialize};

#[cfg(feature = "ssr")]
use super::{AuthenticatedContext, IntoServerFnErrorCore};

/// One registered device, as this and `GET /api/v1/push/subscriptions` list it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PushDevice {
    pub id: i32,
    pub device_label: Option<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PushSettings {
    /// `None` when the server cannot send push notifications.
    pub public_key: Option<String>,
    pub devices: Vec<PushDevice>,
}

#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_push_settings() -> Result<PushSettings, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let public_key = kyomi_agent::web_push::public_key(
        ac.ctx.config.vapid_private_key.as_deref(),
        ac.ctx.config.vapid_contact.as_deref(),
    )
    .map_err(ServerFnError::new)?;
    let devices = kyomi_auth::push_service::list_user_subscriptions(ac.db(), &ac.auth.user_id)
        .await
        .into_sfn_core()?
        .into_iter()
        .map(|d| PushDevice {
            id: d.id,
            device_label: d.device_label,
            created_at: d.created_at.to_rfc3339(),
            last_used_at: d.last_used_at.map(|at| at.to_rfc3339()),
        })
        .collect();
    Ok(PushSettings { public_key, devices })
}
