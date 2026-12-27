# MCP connection sign-in (outgoing OAuth)

`OAuthService` is the shared orchestration boundary for the browser/provider
routes and server-function callers. It signs in to the MCP connections a
workspace admin defines (`mcp_connection_service`). It does not use datasource
providers, inbound OAuth clients, login grants or Kyomi access tokens.

A sign-in belongs to a connection and to the user who started it. On a `shared`
connection it stores the one shared credential and needs
`Permission::ManageDatasources`, both to start and to finish. On a `private`
connection it stores that user's own credential and nobody else's.

Every HTTP operation uses the `kyomi-mcp-client` safe transport in production,
including protected-resource discovery, authorization-server metadata, dynamic
registration and token exchange. A document over 64 KiB is refused after it is
downloaded. A logical operation has a 30-second total deadline. There is no automatic code-exchange retry, metadata
redirect following, scope escalation, protocol fallback or provider canary.
Injected transports are for deterministic tests or equivalent trusted adapters.

## Addresses

The MCP server and its authorization server must be HTTPS on every deployment.
Kyomi Cloud reaches public addresses only; self-hosted and desktop may reach a
private network.

Kyomi's own address (`frontend_url`) must be an HTTPS origin, except that a
self-hosted server or the desktop app may use `http` on `localhost` or a
loopback IP (RFC 8252); no other `http` address is accepted. Over loopback
`http` the port can change between launches, so the client is always registered
dynamically (with `application_type` `native`): operator registrations and the
client metadata document are not used, and a provider without dynamic
registration is reported as unsupported.

The callback URI is fixed at `/api/v1/mcp-connections/oauth/callback`; requests
cannot supply it. The owned client metadata document is served at
`/api/v1/mcp-connections/oauth/client-metadata.json`. An operator may configure
`MCP_CONNECTION_OAUTH_CLIENTS_JSON` as a map keyed by **exact issuer**, with
`client_id`, optional `client_secret`, and `token_endpoint_auth_method` (`none`,
`client_secret_post`, or `client_secret_basic`). This deployment-only input is
never a browser DTO, Debug field, HTTP response or error message.

Client selection prioritizes exact-issuer operator registration, then advertised
client metadata documents, then advertised DCR. The adapter follows RFC9728
resource metadata and RFC8414/OIDC discovery, including issuers containing path
components. Resource and issuer equality use the original advertised identifiers,
not a suffix or normalized-host comparison.

The callback address is the same for every issuer, so it requires advertised RFC9207 issuer-response support and an
exact `iss` on every success/error callback, checked before state consumption or
code exchange. Issuer-less providers receive an actionable unsupported result.
There is no fallback based only on state, PKCE, or pre-registration. This follows
RFC9700 sections 2.1 and 4.4.2 (issuer identification); issuer-distinct redirect registration is not
implemented. In the attack this prevents, malicious issuer A advertises honest
issuer H's authorization endpoint but A's token endpoint. H issues a code for
the stored PKCE challenge. Accepting H's issuer-less response using only the
A-bound state would send both H's code and the verifier to A, which could redeem
them at H. Mandatory response issuer comparison rejects both omitted `iss` and
H's `iss` before any exchange to A. Both database regressions exercise this
endpoint pairing, including A lying about issuer-response support.

## Trakkt acceptance dependency

**Integrated Trakkt acceptance is blocked by upstream conformance work.** Local
read-only source was inspected at Trakkt commit
`9efb657cf4dc1b7708c99d597522463900302125`:

- `/home/jason/repos/trakkt/apps/server/src/routes/mcp.rs:121` advertises the root
  protected-resource metadata URL from `/mcp`. Upstream must point that challenge
  to `/.well-known/oauth-protected-resource/mcp`, whose resource is the exact
  requested `/mcp` endpoint.
- `/home/jason/repos/trakkt/apps/server/src/routes/oauth.rs:152` returns the base
  origin as `resource` there; the path-specific handler at line 174 returns
  `base/path`. RFC9728 section 3.3 requires the challenge-discovered resource to
  match the requested `/mcp` resource. Kyomi rejects the current root response
  rather than accepting arbitrary parent or sibling resources.
- The same `oauth.rs:105` authorization metadata omits
  `authorization_response_iss_parameter_supported`. Even with the resource
  challenge corrected, Kyomi rejects this issuer-less shared-callback contract
  until Trakkt returns the exact issuer on both `/api/v1/oauth/authorize` and
  `/api/v1/oauth/authorize/continue` authorization redirects (including OAuth
  error responses). Only once both paths implement that contract should its
  metadata advertise `authorization_response_iss_parameter_supported: true`.
- `oauth.rs:865` returns a DCR response without
  `token_endpoint_auth_method`. This public-client response shape is supported
  for the explicitly requested and advertised `none` method, but does not cure
  either discovery or mix-up-defense blocker above.

The deterministic Trakkt-shaped fixture preserves those actual omissions and
root/path distinctions with synthetic hosts. It proves safe rejection on both
databases, then separately proves issuer-support rejection after only the
resource challenge is corrected. The successful generic fixture represents a
conforming issuer, not the current Trakkt implementation. Independent review's
public unauthenticated GETs returned Cloudflare HTTP403/error1010; no live
metadata payload was observed, and no authenticated/live canary was performed.
Upstream Trakkt changes and tracking are outside this ticket and must complete
before integrated acceptance can be claimed.

Discovery returns the offered scopes and selected issuer for consent. The page asks the
person to agree before it starts. Starting requires the MCP address the consent
was given for and an exact issuer match; selected scopes must be a subset of those offered. An empty
selection cannot silently ask for a provider's default scopes when metadata
offers specific scopes. Scope failures are typed by `authorization_required`
into reconnect/step-up states; they never start a new flow or expand a grant
automatically.

State is 32 random bytes, stored only as a hash in `mcp_auth_transactions`. Its
encrypted payload contains the PKCE verifier and client credentials, and the row
binds the user, connection, MCP address, exact issuer/resource and redirect URI.
State expires after ten minutes. Starting again replaces the pending sign-in for
the same credential (the shared one, or the user's own).

A callback claims the row before exchanging its code, so a state is exchanged at
most once, and the row is removed only in the transaction that stores the
credential, under a lock on the connection row. Changing the connection's
address, credential mode or authentication kind deletes pending sign-ins, so a
callback already exchanging its code stores nothing. A claimed row left by a
failed exchange or a stopped server is removed by the daily expiry cleanup.
Network operations never hold database locks. Wrong users and issuers cannot
consume the valid state. Callback errors omit provider prose; success redirects
only to a validated relative return path.

OAuth credentials are opaque encrypted JSON in the existing secret store:
access/optional refresh token, exact issuer/resource, token endpoint and client
authentication, consented scopes and optional expiry.
`McpAuthorizer::authorization` is the trusted dispatch adapter: for a connection
and the acting user it returns the MCP address and the header to send, renewing
the token first when it is due. It returns no browser-safe DTO. Why there is no
header is a typed `McpAuthorizationError`; `mcp_call` turns it into the codes a
caller sees.

## Token refresh

An OAuth credential with a refresh token is renewed when it is used with 120
seconds or less left (one call's four operations of up to 30 seconds:
`server/discover`, `initialize`, `tools/list` and `tools/call`). One
without a refresh token is used until it expires and then asks for a new
sign-in; one without an expiry is never renewed. The request uses the stored
token endpoint, client authentication and resource, over the same transport and
address rules as sign-in. A response that names no refresh token keeps the
stored one. The scopes consented at sign-in stay as they are: a response may
name fewer, never more.

**One refresh per credential, across servers.** The caller claims the credential
row with a single conditional update that lasts 60 seconds, then asks the
provider in its own task, so a caller that goes away does not drop the answer.
No lock or transaction is held over the request. Meanwhile other callers use the
stored token if it has not expired; otherwise they read the row every 100 ms
until it changes or the claim ends. A caller that finds a new credential uses it
while it has not expired, however short its life.

**Results.** New tokens and `needs_sign_in` are written under the lock on the
connection row, and only if the secret the refresh started from is still stored (every encryption has a
random nonce, so equal ciphertext is the same secret). Sign-out, connection
delete, a change of address, mode or authentication kind, and a new sign-in
therefore win over a refresh in flight.

- New tokens are stored on that condition alone, even if the claim has run out.
- `invalid_grant` sets `needs_sign_in`, only while the refresher still holds the
  claim.
- No answer (transport failure, timeout, 408, 429 or a server error) or any
  other refusal leaves the credential as it was and ends the claim. The callers
  waiting on it get the same error without asking the provider again; a later
  call may try. If the token still works, it is used instead.
- A database failure changes nothing; the claim is left to run out.

**What cannot be recovered.** Many providers replace the refresh token on each
use. If the server stops, or the database fails, after the provider has answered
and before the new token is stored, that token is lost. The next refresh is
refused and the credential needs a new sign-in.

**Starting from the page.** Settings reads where the sign-in would go
(`discover_mcp_sign_in`), asks the person to agree, and opens
`GET /api/v1/mcp-connections/oauth/{connection}/connect` with the agreed issuer,
resource, scopes and credential mode (`mode`: the shared sign-in or the person's
own). That request starts the sign-in and redirects to the
provider. It is a `GET` because a window can only be opened on one, so it accepts
only a request the browser marks `Sec-Fetch-Site: same-origin`: another site, a
link typed or followed from elsewhere, and a request without the header are
refused before anything is read or sent. The session cookie alone would not be
enough (its `SameSite` value is configurable, and personal mode has no login).
The callback returns to `/settings/mcp?open={slug}&sign_in=done|failed`; a
callback whose state cannot be trusted shows a page in the sign-in window
instead of redirecting.

The cross-site provider callback GET renders a scriptless, escaped same-origin
completion form. This preserves Kyomi's `SameSite=Strict` session cookies: the
subsequent POST authenticates the current browser user and requires the exact
same-origin Origin header before invoking the callback service. It never stores
code/state in browser storage, relaxes login cookies, executes inline script, or
exchanges a code before authentication. Its exact GET path receives the existing
scriptless OAuth CSP with `form-action 'self'`. Route contracts exercise the real
security-header middleware and cookie authentication, including malicious markup.

HTTP responses, including extraction/authentication errors, use `no-store` and
`strict-origin` (never `no-referrer`, which would make the completion form post
`Origin: null`). Global HTTP tracing records method and path only; callback code,
state, authorization headers and bodies are omitted. The OAuth types and
credential-bearing service/configuration have no Debug implementation.

Verification is split into persisted-flow SQLite/Postgres tests, bounded
metadata/challenge/egress tests, real production-handler connect/callback contract
tests on both databases, and the installed global HTTP span's redaction test.
Postgres is required, never silently skipped. Existing CI's workspace `--lib
--bins --tests` sweep includes these tests without a browser or compiled UI.

Primary references:
- https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization
- https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/authorization-server-discovery
- https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration
- https://www.rfc-editor.org/rfc/rfc9728.html
- https://www.rfc-editor.org/rfc/rfc8414.html

- https://www.rfc-editor.org/rfc/rfc9700.html#section-4.4.2
- https://www.rfc-editor.org/rfc/rfc9207.html
