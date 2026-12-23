# Outbound MCP client

`kyomi-mcp-client` is independent of the durable `agent-runtime` kernel and of
product identity and credential storage. Consumers supply one connection's explicit
remote authorization. Kyomi's only tool caller is `kyomi_auth::mcp_call`.
Use `SafeHttpClient` for **all** remote HTTP, including OAuth metadata, registration,
token/revocation and resource downloads. Never create a separate unrestricted client.
`HttpRequest` accepts form content types for OAuth and exposes the authentication
challenge and retry-after response headers. It does not accept incoming cookies,
proxy settings, arbitrary headers or cross-authority redirects.

Default egress (`DeploymentPolicy::default`, used on Kyomi Cloud) permits HTTPS public
unicast only. `DeploymentPolicy::any_address`, for self-hosted servers and the desktop
app, permits any address, private networks and loopback included, over HTTPS or HTTP.
Under either policy each request validates every DNS answer, pins the connector to
those answers, verifies the actual peer address and refuses redirects.
`DeploymentPolicy::allow_private_https_origins` is for trusted administrator startup
configuration only: do not expose it through connection/user DTOs. It allows an exact
HTTPS origin, retaining certificate checks.

`McpClient::new` speaks the revision it is given. `McpClient::connect` finds it out:
it sends `server/discover` before anything else, so no tool call is ever sent twice.

| Answer to `server/discover` | Result |
| --- | --- |
| A result | `2026-07-28` |
| JSON-RPC `-32020`, `-32021` or `-32022` | a `2026-07-28` server that cannot be used; except `-32022` listing `2025-03-26` and not `2026-07-28`: `2025-03-26` |
| `-32601` (any status but 401, 403, 408, 429), another JSON-RPC error on 2xx, or any other 4xx whatever the body | `2025-03-26`: `initialize` |
| 401, 403, 408, 429, 5xx, timeout, DNS or transport failure | an error; nothing else is sent |

The 2026-07-28 specification lets a client call `server/discover` first and says to
cache the answer per origin. Nothing is cached, because nothing is kept between calls,
so a `2025-03-26` server costs one more request each time. An `initialize` answer with
any other revision is an error.

Supported revisions:

- `2026-07-28`: per-request metadata, standard and schema parameter headers,
  stateless `server/discover`, no initialize/session/DELETE/cancel notification.
  Dropping the request future closes the HTTP response stream to cancel.
- `2025-03-26`: initialize, empty client capabilities, initialized notification,
  optional session header, invocation-bound cancellation notification and session DELETE.
  Dropping a client that still holds a session sends the DELETE from a spawned task.
  Expired sessions fail; they are never recreated while replaying an interrupted call.

No stdio, old HTTP+SSE transport, server requests, sampling, elicitation, roots, tasks,
prompt import, subscriptions, SSE reconnection or automatic mutation retry is enabled.
Tools must first be listed to obtain the validated header schema. Invalid modern
header annotations are excluded. `list_tools_catalog` returns valid tools plus
rejected-tool diagnostics (exact remote name and static reason); rejected names
still take part in duplicate-name checks. `list_tools_answer` also gives the text of
a server that answers the listing with a JSON-RPC error. The compatibility
`list_tools` port returns only valid definitions. Discovery UIs use the diagnostic
catalog port rather than hiding exclusions. Remote results and JSON-RPC errors are typed outcomes;
remote text is untrusted and should not be logged as credentials or instructions.

`call_tool_cancellable` accepts a one-shot cancellation receiver tied to exactly one
live invocation. It sends the matching legacy cancellation notification or drops the
modern response stream; callers cannot cancel initialization or arbitrary request IDs.
Each operation (discover, initialize, list, call, close) has one 30 s deadline,
including lock waits, control POSTs and catalog pagination (`close` bounds its
DELETE only), and connecting has 5 s.

Every `Error` reports `DispatchCertainty`. Only `NotSent` proves the action was not
submitted. `MayHaveBeenSent` and `ResponseReceived` errors both require unknown-write
handling if no complete result was persisted. A received HTTP status is not proof that
a mutation failed. Every request is submitted once: reads are not retried either. There
is no limit on request, response, frame or catalog size, on the number of tools, pages
or notifications, or on how many requests run at once.

## Compatibility decision (2026-10-17)

Reviewed official Rust SDK `rmcp` **3.5.1**, especially features `client`,
`transport-streamable-http-client` and `transport-streamable-http-client-reqwest`.
It supports both eras, but its worker owns session recovery/ordinary POST retries,
SSE resumption and body parsing. A custom HTTP implementation alone does not expose
our required pre-send certainty and unsupported-capability boundary at the client
port. This release uses a small explicit JSON-RPC compatibility
adapter over the existing locked `reqwest` **0.12.28**, with `retry::never()`, redirect
and proxy handling disabled. No `rmcp` features/dependency or subprocess code is linked.
This is a bounded feature subset, not a claim of full general-purpose SDK conformance.

Primary references checked for the two separate semantics:

- [Modern HTTP](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http)
- [Modern versioning](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning)
- [Legacy HTTP](https://modelcontextprotocol.io/specification/2025-03-26/basic/transports)
- [Official Rust SDK](https://github.com/modelcontextprotocol/rust-sdk)
- [SDK transport source](https://github.com/modelcontextprotocol/rust-sdk/blob/main/crates/rmcp/src/transport/streamable_http_client.rs)

The sibling Trakkt server's `apps/server/src/routes/mcp.rs` independently confirms
its pinned `2025-03-26` initialize/result, session and 202 notification shapes.
`conformance.rs` encodes those shapes without calling a real account. CI executes
`cargo test --locked --no-fail-fast -p kyomi-mcp-client`, including isolated actual
HTTP socket fixtures for the production egress path. There are no browser/UI changes.
