// SPDX-License-Identifier: AGPL-3.0-or-later
//! The header an outbound MCP call sends, renewing an OAuth token first when it
//! is about to expire. One refresh runs per stored credential, across every
//! server sharing the database: the caller that claims the row asks the
//! provider, and the others use a token that still works or wait for the row to
//! change. No database lock or transaction is held over the provider call.
use super::callback::{TokenGrant, authenticate_client};
use super::*;
use crate::mcp_connection_service::{
    RefreshTarget, RefreshWrite, StoredCredential, claim_refresh, end_failed_refresh,
    finish_refresh, stored_connection,
};

/// A token with this long or less to live is renewed before it is used. One
/// call sends it on `server/discover`, on `initialize` and its notification (an
/// older server), on `tools/list` and on `tools/call`: four operations of up to
/// 30 s each.
const RENEW_WITHIN_SECS: i64 = 120;
/// How long a claim keeps other callers from refreshing the same credential.
/// Longer than the transport's 30 s request deadline, so only a stopped or
/// stalled server's claim is taken over.
const CLAIM_SECS: i64 = 60;
/// How often a waiting caller reads the row.
const POLL: Duration = Duration::from_millis(100);

/// Where to connect and the header to send. Secret: never log it or put it in a
/// DTO.
pub struct McpAuthorization {
    pub endpoint: String,
    /// `None` for a connection without authentication.
    pub header: Option<String>,
}

/// Resolves the credential of an outbound MCP call.
#[derive(Clone)]
pub struct McpAuthorizer {
    http: Arc<dyn HttpTransport>,
    /// Lets a test know that a caller has started waiting for another's refresh.
    #[cfg(test)]
    pub(super) waiting: Arc<tokio::sync::Semaphore>,
    /// Lets a test act between a caller reading the row and claiming it.
    #[cfg(test)]
    pub(super) before_claim: Option<Arc<Gate>>,
}

#[cfg(test)]
pub(super) struct Gate {
    pub(super) reached: tokio::sync::Semaphore,
    pub(super) open: tokio::sync::Semaphore,
}
#[cfg(test)]
impl Gate {
    async fn pass(&self) {
        self.reached.add_permits(1);
        if let Ok(permit) = self.open.acquire().await {
            permit.forget();
        }
    }
}

/// Why a refresh did not give a new token. The credential is left as it was.
#[derive(Clone, Copy)]
enum Failure {
    /// No usable answer: transport failure, timeout, rate limit, server error.
    Unreachable,
    /// The provider answered and refused, for a reason other than the token.
    Refused,
}
impl Failure {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::Refused => "refused",
        }
    }
    fn parse(value: &str) -> Self {
        match value {
            "refused" => Self::Refused,
            _ => Self::Unreachable,
        }
    }
    fn error(self) -> McpAuthorizationError {
        match self {
            Self::Unreachable => McpAuthorizationError::RenewalUnreachable,
            Self::Refused => McpAuthorizationError::RenewalRefused,
        }
    }
}

/// Why there is no header to send. No variant carries a secret, an address or a
/// provider's text.
#[derive(Debug, thiserror::Error)]
pub enum McpAuthorizationError {
    /// No such connection in the workspace, or the user is not an active member
    /// of it.
    #[error("The MCP connection was not found")]
    ConnectionNotFound,
    /// Nothing is stored for this user (private) or for everyone (shared).
    #[error("Not signed in to the MCP connection")]
    NotSignedIn,
    /// The stored sign-in can no longer be used.
    #[error("The MCP sign-in is no longer accepted; sign in again")]
    SignInRejected,
    /// The token expired and the provider refused to renew it.
    #[error("The provider refused to renew the MCP sign-in; signing in again may fix it")]
    RenewalRefused,
    /// The token expired and the provider could not be asked to renew it.
    #[error("The MCP sign-in could not be renewed: the provider did not answer; try again")]
    RenewalUnreachable,
    /// A database or decryption failure.
    #[error(transparent)]
    Internal(#[from] Error),
}

enum Outcome {
    /// The new access token.
    Renewed(String),
    /// The stored credential or its claim changed first: read it again.
    Superseded,
    SignInAgain,
    Failed(Failure),
}

impl McpAuthorizer {
    pub fn new(http: Arc<dyn HttpTransport>) -> Self {
        Self {
            http,
            #[cfg(test)]
            waiting: Arc::new(tokio::sync::Semaphore::new(0)),
            #[cfg(test)]
            before_claim: None,
        }
    }

    pub fn production(deployment: Deployment) -> Result<Self> {
        Ok(Self::new(production_transport(deployment)?))
    }

    /// The sign-in service of the Kyomi server `config` describes, reaching
    /// providers the way this authorizer does. It fails when Kyomi's own
    /// address or the operator's client settings cannot be used.
    pub fn sign_in_service(&self, config: &kyomi_core::Config) -> Result<OAuthService> {
        let settings = OAuthSettings::for_config(config)
            .map_err(|_| invalid(SIGN_IN_UNAVAILABLE))?;
        Ok(OAuthService::new(self.http.clone(), settings))
    }

    /// The transport refreshes go through, which carries MCP calls too.
    pub(crate) fn transport(&self) -> Arc<dyn HttpTransport> {
        self.http.clone()
    }

    /// The header for `user_id` calling `connection_id` in `workspace_id`: from
    /// the shared credential, or the user's own in private mode. A deactivated
    /// user, or one who is not an active member of the workspace, gets nothing.
    pub async fn authorization(
        &self,
        pool: &DbPool,
        workspace_id: &str,
        user_id: &str,
        connection_id: &str,
        key: &[u8; 32],
    ) -> std::result::Result<McpAuthorization, McpAuthorizationError> {
        // The secret this call found first, and the refresh that had already
        // failed by then.
        let mut found: Option<(String, Option<String>)> = None;
        #[cfg(test)]
        let mut counted_as_waiting = false;
        loop {
            let stored = stored_connection(pool, workspace_id, user_id, connection_id)
                .await
                .map_err(|error| match error {
                    Error::NotFound(_) => McpAuthorizationError::ConnectionNotFound,
                    other => McpAuthorizationError::Internal(other),
                })?;
            let endpoint = stored.endpoint;
            let secret = stored
                .credential
                .as_ref()
                .map(|c| crate::encryption::decrypt(&c.encrypted_secret, key).map(McpSecret))
                .transpose()?;
            let ready = |secret: Option<&McpSecret>| {
                Ok::<_, McpAuthorizationError>(McpAuthorization {
                    header: authorization_from_secret(stored.auth_kind, &endpoint, secret)?,
                    endpoint: endpoint.clone(),
                })
            };
            let (Some(row), Some(secret)) = (stored.credential, secret) else {
                return ready(None);
            };
            if stored.auth_kind != McpAuthKind::Oauth {
                return ready(Some(&secret));
            }
            if row.needs_sign_in {
                return Err(McpAuthorizationError::SignInRejected);
            }
            let credential: Credential =
                serde_json::from_str(secret.expose()).map_err(|_| provider_error())?;
            let expires_at = credential.expires_at;
            let now = chrono::Utc::now().timestamp();
            let expired = has_passed(expires_at);
            let due = expires_at
                .is_some_and(|at| at <= now + RENEW_WITHIN_SECS);
            let (first_secret, failed_before) = found.get_or_insert_with(|| {
                let failed = row.refresh_failure.as_ref().and(row.refresh_claim.clone());
                (row.encrypted_secret.clone(), failed)
            });
            let changed = *first_secret != row.encrypted_secret;
            // A credential that replaced the one this call found is used while
            // it lasts, however short its life: renewing it again at once would
            // make each waiting caller refresh in turn.
            if credential.refresh_token.is_none()
                || credential.resource != endpoint
                || !due
                || (changed && !expired)
            {
                return ready(Some(&secret));
            }
            if claim_is_live(&row, now) {
                if !expired {
                    return ready(Some(&secret));
                }
                #[cfg(test)]
                if !std::mem::replace(&mut counted_as_waiting, true) {
                    self.waiting.add_permits(1);
                }
                tokio::time::sleep(POLL).await;
                continue;
            }
            // A refresh that ran while this call did has failed: report it,
            // rather than have every concurrent caller ask the provider in turn.
            if let Some(failure) = row.refresh_failure.as_deref()
                && row.refresh_claim != *failed_before
            {
                if !expired {
                    return ready(Some(&secret));
                }
                return Err(Failure::parse(failure).error());
            }
            let target = RefreshTarget {
                connection_id: connection_id.to_owned(),
                endpoint: endpoint.clone(),
                owner: match stored.credential_mode {
                    McpCredentialMode::Shared => String::new(),
                    McpCredentialMode::Private => user_id.to_owned(),
                },
                encrypted_secret: row.encrypted_secret,
                previous_claim: row.refresh_claim.unwrap_or_default(),
                claim: uuid::Uuid::new_v4().simple().to_string(),
            };
            // Claim and refresh in their own task: a caller that goes away
            // must leave neither a claim no one works on, nor lose a refresh
            // token the provider has already replaced.
            let http = self.http.clone();
            let (pool, key) = (pool.clone(), *key);
            #[cfg(test)]
            let gate = self.before_claim.clone();
            let refresh = tokio::spawn(async move {
                #[cfg(test)]
                if let Some(gate) = gate {
                    gate.pass().await;
                }
                let connection_id = target.connection_id.clone();
                let result = claim_and_refresh(http, pool, key, target, credential).await;
                // Logged here: the caller may be gone, and a lost token must
                // leave a trace.
                if let Err(error) = &result {
                    tracing::warn!(%connection_id, %error, "MCP token refresh could not be recorded");
                }
                result
            });
            match refresh
                .await
                .map_err(|_| Error::Internal("MCP token refresh stopped".into()))??
            {
                Outcome::Renewed(access_token) => {
                    return Ok(McpAuthorization {
                        header: Some(format!("Bearer {access_token}")),
                        endpoint,
                    });
                }
                Outcome::Superseded => continue,
                Outcome::SignInAgain => return Err(McpAuthorizationError::SignInRejected),
                // Renewal was early and the stored token still works, which
                // it may have stopped doing while the provider was asked.
                Outcome::Failed(_) if !has_passed(expires_at) => return ready(Some(&secret)),
                Outcome::Failed(failure) => return Err(failure.error()),
            }
        }
    }
}

fn claim_is_live(row: &StoredCredential, now: i64) -> bool {
    row.refresh_claim_expires_at.is_some_and(|at| at > now)
}

/// Claim the row, ask the provider for new tokens and write what came of it.
/// No retry.
async fn claim_and_refresh(
    http: Arc<dyn HttpTransport>,
    pool: DbPool,
    key: [u8; 32],
    target: RefreshTarget,
    credential: Credential,
) -> Result<Outcome> {
    let claimed_until = chrono::Utc::now().timestamp() + CLAIM_SECS;
    if !claim_refresh(&pool, &target, claimed_until).await? {
        return Ok(Outcome::Superseded);
    }
    let failure = match request_tokens(http.as_ref(), &credential).await {
        Ok(Some(grant)) => {
            let renewed = Credential {
                access_token: grant.access_token,
                refresh_token: grant.refresh_token.or(credential.refresh_token),
                expires_at: grant.expires_at,
                ..credential
            };
            let encoded = serde_json::to_string(&renewed).map_err(|_| provider_error())?;
            let encrypted = crate::encryption::encrypt(&encoded, &key)?;
            // A database failure here leaves the claim to expire.
            let stored =
                finish_refresh(&pool, &target, RefreshWrite::Store(&encrypted)).await?;
            return Ok(if stored {
                Outcome::Renewed(renewed.access_token)
            } else {
                Outcome::Superseded
            });
        }
        Ok(None) => {
            return Ok(
                if finish_refresh(&pool, &target, RefreshWrite::NeedsSignIn).await? {
                    Outcome::SignInAgain
                } else {
                    Outcome::Superseded
                },
            );
        }
        Err(failure) => failure,
    };
    tracing::warn!(
        connection_id = %target.connection_id,
        reason = failure.as_str(),
        "MCP token refresh failed"
    );
    end_failed_refresh(&pool, &target, failure.as_str()).await?;
    Ok(Outcome::Failed(failure))
}

/// The refresh token grant. `Ok(None)`: the provider rejected the refresh token.
async fn request_tokens(
    http: &dyn HttpTransport,
    credential: &Credential,
) -> std::result::Result<Option<TokenGrant>, Failure> {
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }
    let (body, authorization) = refresh_request(credential).map_err(|_| Failure::Refused)?;
    // The transport bounds the request, well inside the claim.
    let response = egress(
        http,
        reqwest::Method::POST,
        &credential.token_endpoint,
        body,
        Some("application/x-www-form-urlencoded"),
        authorization,
    )
    .await
    .map_err(|_| Failure::Unreachable)?;
    match response.status {
        200 => TokenGrant::parse(&response.body, &credential.scopes)
            .map(Some)
            .map_err(|_| Failure::Refused),
        408 | 429 | 500.. => Err(Failure::Unreachable),
        _ => match serde_json::from_slice::<Refusal>(&response.body) {
            Ok(refusal) if refusal.error == "invalid_grant" => Ok(None),
            _ => Err(Failure::Refused),
        },
    }
}

/// The grant's form and `Authorization` header.
fn refresh_request(credential: &Credential) -> Result<(Vec<u8>, Option<String>)> {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.extend_pairs([
        ("grant_type", "refresh_token"),
        (
            "refresh_token",
            credential.refresh_token.as_deref().unwrap_or_default(),
        ),
        ("resource", &credential.resource),
    ]);
    let authorization = authenticate_client(
        &mut form,
        &credential.auth_method,
        &credential.client_id,
        credential.client_secret.as_deref(),
    )?;
    Ok((form.finish().into_bytes(), authorization))
}
