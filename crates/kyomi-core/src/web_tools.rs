// SPDX-License-Identifier: AGPL-3.0-or-later

//! Web search / web fetch configuration (KYO-969).
//!
//! The chat agent has two internal tools, `web_search` and `web_fetch`. Each
//! one is backed by a *backend* selected purely by configuration, the same way
//! the LLM provider is (`LLM_PROVIDER`):
//!
//! * `WEB_SEARCH_PROVIDER` / `WEB_FETCH_PROVIDER` (no default: unset = tool absent) — `tavily`, `linkup`,
//!   `builtin` (fetch only: Kyomi's own SSRF-hardened fetcher), `anthropic`,
//!   `openrouter` or `none`.
//! * `WEB_SEARCH_API_KEY` / `WEB_FETCH_API_KEY`, `WEB_SEARCH_BASE_URL` /
//!   `WEB_FETCH_BASE_URL` — for Kyomi-executed backends.
//! * `WEB_SEARCH_OPTIONS` / `WEB_FETCH_OPTIONS` — a JSON object passed through
//!   to the backend untouched (engine names, `max_uses`, domain lists, ...).
//!   Deliberately not a closed set: vendors change these.
//!
//! Two shapes of backend exist. *Kyomi-executed* backends (`tavily`, `linkup`,
//! `builtin`) are run by Kyomi, which applies its own caps and fencing.
//! *Provider-executed* backends (`anthropic`, `openrouter`) add a server tool to
//! the LLM request and the LLM provider runs it; they are only valid with a
//! matching LLM provider, which [`WebToolsSettings::validate`] checks at
//! startup.

use std::fmt;

/// Default for [`WebCaps::per_turn_search`] (owner-confirmed 2026-11-16).
pub const DEFAULT_SEARCHES_PER_TURN: u32 = 5;
/// Default for [`WebCaps::per_turn_fetch`] (owner-confirmed 2026-11-16).
pub const DEFAULT_FETCHES_PER_TURN: u32 = 5;
/// Default for [`WebCaps::workspace_monthly`] (owner-confirmed 2026-11-16).
pub const DEFAULT_WORKSPACE_MONTHLY: u32 = 200;
/// Default for [`WebCaps::global_monthly`] (owner-confirmed 2026-11-16).
pub const DEFAULT_GLOBAL_MONTHLY: u32 = 1000;

/// Which tool a backend serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WebToolKind {
    Search,
    Fetch,
}

impl WebToolKind {
    /// The internal agent tool name.
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Search => "web_search",
            Self::Fetch => "web_fetch",
        }
    }

    /// Env-var prefix, for messages. The variables themselves are [`Self::env_names`].
    fn env_prefix(self) -> &'static str {
        match self {
            Self::Search => "WEB_SEARCH",
            Self::Fetch => "WEB_FETCH",
        }
    }

    /// The tool's four variables, each written out as a literal so the
    /// classification scan (`tests/env_vars_classified.rs`) sees it.
    fn env_names(self) -> WebToolEnv {
        match self {
            Self::Search => WebToolEnv {
                provider: crate::env_name!("WEB_SEARCH_PROVIDER"),
                api_key: crate::env_name!("WEB_SEARCH_API_KEY"),
                base_url: crate::env_name!("WEB_SEARCH_BASE_URL"),
                options: crate::env_name!("WEB_SEARCH_OPTIONS"),
            },
            Self::Fetch => WebToolEnv {
                provider: crate::env_name!("WEB_FETCH_PROVIDER"),
                api_key: crate::env_name!("WEB_FETCH_API_KEY"),
                base_url: crate::env_name!("WEB_FETCH_BASE_URL"),
                options: crate::env_name!("WEB_FETCH_OPTIONS"),
            },
        }
    }
}

/// The environment variables of one web tool.
struct WebToolEnv {
    provider: crate::env_vars::EnvName,
    api_key: crate::env_vars::EnvName,
    base_url: crate::env_vars::EnvName,
    options: crate::env_vars::EnvName,
}

/// A backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WebBackendKind {
    /// Tavily search / extract API (Kyomi-executed).
    Tavily,
    /// Linkup search / fetch API (Kyomi-executed).
    Linkup,
    /// Kyomi's own fetcher (Kyomi-executed; fetch only).
    Builtin,
    /// Anthropic server tools (`LLM_PROVIDER=anthropic` only).
    Anthropic,
    /// OpenRouter server tools (OpenRouter base URL only).
    OpenRouter,
    /// Tool disabled.
    #[default]
    None,
}

impl fmt::Display for WebBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tavily => "tavily",
            Self::Linkup => "linkup",
            Self::Builtin => "builtin",
            Self::Anthropic => "anthropic",
            Self::OpenRouter => "openrouter",
            Self::None => "none",
        })
    }
}

impl WebBackendKind {
    /// Parse a backend name (case-insensitive) for the given tool.
    pub fn parse(tool: WebToolKind, s: &str) -> crate::Result<Self> {
        let kind = match s.trim().to_lowercase().as_str() {
            "tavily" => Self::Tavily,
            "linkup" => Self::Linkup,
            "builtin" => Self::Builtin,
            "anthropic" => Self::Anthropic,
            "openrouter" => Self::OpenRouter,
            "none" => Self::None,
            other => {
                return Err(crate::Error::Internal(format!(
                    "unknown {} backend: {other:?}. Supported: tavily, linkup, builtin (fetch only), \
                     anthropic, openrouter, none",
                    tool.env_prefix()
                )));
            }
        };
        if kind == Self::Builtin && tool == WebToolKind::Search {
            return Err(crate::Error::Internal(
                "WEB_SEARCH_PROVIDER=builtin is not supported: Kyomi has no search index of its own".into(),
            ));
        }
        Ok(kind)
    }

    /// Whether the LLM provider (not Kyomi) executes this backend.
    pub fn is_provider_executed(self) -> bool {
        matches!(self, Self::Anthropic | Self::OpenRouter)
    }

    /// Whether this backend needs an API key from Kyomi's config.
    pub fn needs_api_key(self) -> bool {
        matches!(self, Self::Tavily | Self::Linkup)
    }
}

/// Raw (unparsed) configuration of one tool's backend.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebBackendSettings {
    /// Backend name; `None` = not configured (there is no default backend: the tool
    /// is off).
    pub provider: Option<String>,
    /// API key for Kyomi-executed backends.
    pub api_key: Option<String>,
    /// Base-URL override for Kyomi-executed backends.
    pub base_url: Option<String>,
    /// Opaque JSON-object options passed through to the backend.
    pub options: Option<String>,
}

/// A resolved backend ready to be constructed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WebBackendConfig {
    pub kind: WebBackendKind,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    /// Opaque options; always a JSON object (empty when unset).
    pub options: serde_json::Map<String, serde_json::Value>,
    /// Operator domain allow list for the `builtin` fetcher (empty = any public host).
    pub allowed_domains: Vec<String>,
    /// Operator domain deny list for the `builtin` fetcher.
    pub blocked_domains: Vec<String>,
}

/// Usage caps. Owner-confirmed defaults; all env-configurable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebCaps {
    pub per_turn_search: u32,
    pub per_turn_fetch: u32,
    pub workspace_monthly: u32,
    pub global_monthly: u32,
}

impl Default for WebCaps {
    fn default() -> Self {
        Self {
            per_turn_search: DEFAULT_SEARCHES_PER_TURN,
            per_turn_fetch: DEFAULT_FETCHES_PER_TURN,
            workspace_monthly: DEFAULT_WORKSPACE_MONTHLY,
            global_monthly: DEFAULT_GLOBAL_MONTHLY,
        }
    }
}

/// All web-tool settings of an instance.
#[derive(Debug, Clone, PartialEq)]
pub struct WebToolsSettings {
    pub search: WebBackendSettings,
    pub fetch: WebBackendSettings,
    pub caps: WebCaps,
    /// Whether watches / scheduled runs may use the web tools (chat-only by default).
    pub in_unattended_runs: bool,
    /// `WEB_FETCH_ALLOWED_DOMAINS`: when non-empty the `builtin` fetcher may only
    /// fetch these domains (and their subdomains).
    pub fetch_allowed_domains: Vec<String>,
    /// `WEB_FETCH_BLOCKED_DOMAINS`: the `builtin` fetcher never fetches these
    /// domains (or their subdomains). Checked before the allow list.
    pub fetch_blocked_domains: Vec<String>,
    /// Cap variables that were set but are not non-negative integers, and domain-list
    /// entries that are not bare domain names; reported by
    /// [`validate`](Self::validate) instead of silently falling back to a default.
    pub invalid_caps: Vec<String>,
}

/// Parse a comma-separated domain list into normalised bare domains (lower-case,
/// IDN converted to punycode, trailing dot and a leading `*.` / `.` removed). A listed
/// domain matches itself and all its subdomains. Entries that can never match a URL
/// host (a scheme, path, port, space, other wildcard, or not a valid host name) are
/// reported through `invalid` so a deny entry cannot silently fail open; a variable
/// that is set but yields no valid entry is invalid too (an empty allow list would
/// otherwise mean "allow everything").
fn domain_list(
    var: crate::env_vars::EnvName,
    get: &impl Fn(crate::env_vars::EnvName) -> Option<String>,
    invalid: &mut Vec<String>,
) -> Vec<String> {
    let raw = get(var);
    let Some(raw) = raw else { return Vec::new() };
    let mut out = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let bare = entry.trim_start_matches("*.").trim_start_matches('.').trim_end_matches('.');
        let bad = bare.is_empty() || bare.contains(['/', ':', '@', '*', '?', '#', ' ']);
        let host = if bad {
            None
        } else {
            url::Url::parse(&format!("http://{bare}/")).ok().and_then(|u| u.host_str().map(str::to_string))
        };
        match host {
            Some(h) if h.contains('.') || !h.chars().all(|c| c.is_ascii_digit()) => out.push(h),
            _ => invalid.push(format!("{var} entry {entry:?}")),
        }
    }
    if out.is_empty() {
        invalid.push(format!("{var} has no valid domain"));
    }
    out
}

impl Default for WebToolsSettings {
    fn default() -> Self {
        Self::from_lookup(|_| None)
    }
}

/// The LLM side of the compatibility check.
#[derive(Debug, Clone, Copy)]
pub struct LlmFacts<'a> {
    /// Lower-cased provider name (`anthropic`, `openai`, `gemini`).
    pub provider: &'a str,
    pub base_url: Option<&'a str>,
}

/// Whether a base URL points at OpenRouter.
pub fn is_openrouter_base_url(base_url: Option<&str>) -> bool {
    base_url
        .and_then(|u| url::Url::parse(u).ok())
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .is_some_and(|h| h == "openrouter.ai" || h.ends_with(".openrouter.ai"))
}

impl WebToolsSettings {
    /// Read from the process environment.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| crate::env_vars::var(k).ok())
    }

    /// Read from a variable lookup (the environment in production, a map in tests).
    pub fn from_lookup(get: impl Fn(crate::env_vars::EnvName) -> Option<String>) -> Self {
        use crate::env_name;
        let non_empty = |k: crate::env_vars::EnvName| {
            get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
        };
        let backend = |tool: WebToolKind| {
            let names = tool.env_names();
            WebBackendSettings {
                provider: non_empty(names.provider),
                api_key: non_empty(names.api_key),
                base_url: non_empty(names.base_url),
                options: non_empty(names.options),
            }
        };
        let mut invalid_caps = Vec::new();
        let fetch_allowed_domains = domain_list(env_name!("WEB_FETCH_ALLOWED_DOMAINS"), &non_empty, &mut invalid_caps);
        let fetch_blocked_domains = domain_list(env_name!("WEB_FETCH_BLOCKED_DOMAINS"), &non_empty, &mut invalid_caps);
        let mut cap = |k: crate::env_vars::EnvName, default: u32| match non_empty(k) {
            None => default,
            Some(v) => v.parse().unwrap_or_else(|_| {
                invalid_caps.push(k.to_string());
                default
            }),
        };
        let d = WebCaps::default();
        let caps = WebCaps {
            per_turn_search: cap(env_name!("WEB_TOOLS_SEARCHES_PER_TURN"), d.per_turn_search),
            per_turn_fetch: cap(env_name!("WEB_TOOLS_FETCHES_PER_TURN"), d.per_turn_fetch),
            workspace_monthly: cap(env_name!("WEB_TOOLS_WORKSPACE_MONTHLY_CAP"), d.workspace_monthly),
            global_monthly: cap(env_name!("WEB_TOOLS_GLOBAL_MONTHLY_CAP"), d.global_monthly),
        };
        Self {
            search: backend(WebToolKind::Search),
            fetch: backend(WebToolKind::Fetch),
            caps,
            invalid_caps,
            fetch_allowed_domains,
            fetch_blocked_domains,
            in_unattended_runs: non_empty(env_name!("WEB_TOOLS_UNATTENDED"))
                .is_some_and(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes")),
        }
    }

    /// These settings with per-workspace overrides applied. A workspace entry
    /// replaces the instance entry for that tool *entirely* (provider, key, URL
    /// and options), so one workspace's key can never be paired with another
    /// level's provider.
    ///
    /// A workspace `base_url` is ignored: it would let workspace configuration
    /// point Kyomi's server-side requests (carrying the workspace's API key) at an
    /// arbitrary host. Vendors' default endpoints are used.
    pub fn with_workspace_override(
        &self,
        search: Option<WebBackendSettings>,
        fetch: Option<WebBackendSettings>,
    ) -> Self {
        let mut out = self.clone();
        if let Some(s) = search {
            out.search = WebBackendSettings { base_url: None, ..s };
        }
        if let Some(f) = fetch {
            out.fetch = WebBackendSettings { base_url: None, ..f };
        }
        out
    }

    /// These settings with both tools off (`none`), keeping caps and flags.
    pub fn disabled(&self) -> Self {
        let off = WebBackendSettings { provider: Some("none".into()), ..Default::default() };
        Self { search: off.clone(), fetch: off, ..self.clone() }
    }

    fn settings(&self, tool: WebToolKind) -> &WebBackendSettings {
        match tool {
            WebToolKind::Search => &self.search,
            WebToolKind::Fetch => &self.fetch,
        }
    }

    /// Resolve one tool's backend against the instance's LLM provider.
    ///
    /// There is no default backend (owner decision 2026-11-16): when
    /// `*_PROVIDER` is unset the tool is [`ResolvedBackend::Disabled`] — not
    /// registered and not offered to the model. An *explicit* choice that is
    /// incompatible with the LLM provider is an error, not a disable.
    ///
    /// Partial configuration is not an error: a Kyomi-executed backend without its
    /// API key, or an API key / base URL without a provider, resolves to
    /// [`ResolvedBackend::Incomplete`] (a warning, tool absent), mirroring how the
    /// LLM provider treats a partial `LLM_PROVIDER` / `LLM_API_KEY`.
    pub fn resolve(&self, tool: WebToolKind, llm: LlmFacts<'_>) -> crate::Result<ResolvedBackend> {
        let s = self.settings(tool);
        let p = tool.env_prefix();
        let kind = match s.provider.as_deref() {
            Some(name) => WebBackendKind::parse(tool, name)?,
            None => {
                if s.api_key.is_some() || s.base_url.is_some() {
                    return Ok(ResolvedBackend::Incomplete(format!(
                        "{p}_API_KEY / {p}_BASE_URL is set but {p}_PROVIDER is not: the tool is unavailable. \
                         Set {p}_PROVIDER (tavily, linkup, ...) or remove them."
                    )));
                }
                return Ok(ResolvedBackend::Disabled(format!(
                    "{p}_PROVIDER is not configured"
                )));
            }
        };
        if kind == WebBackendKind::None {
            return Ok(ResolvedBackend::Disabled(format!("{p}_PROVIDER=none")));
        }
        if kind.needs_api_key() && s.api_key.is_none() {
            return Ok(ResolvedBackend::Incomplete(format!(
                "{p}_PROVIDER={kind} needs {p}_API_KEY, which is not set: the tool is unavailable. \
                 Set {p}_API_KEY or {p}_PROVIDER=none."
            )));
        }
        Self::check_compat(p, kind, llm)?;
        let options = match s.options.as_deref() {
            None => serde_json::Map::new(),
            Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
                Ok(serde_json::Value::Object(map)) => map,
                _ => {
                    return Err(crate::Error::Internal(format!(
                        "{p}_OPTIONS must be a JSON object"
                    )));
                }
            },
        };
        let fetch = tool == WebToolKind::Fetch;
        Ok(ResolvedBackend::Enabled(WebBackendConfig {
            kind,
            api_key: s.api_key.clone(),
            base_url: s.base_url.clone(),
            options,
            allowed_domains: if fetch { self.fetch_allowed_domains.clone() } else { Vec::new() },
            blocked_domains: if fetch { self.fetch_blocked_domains.clone() } else { Vec::new() },
        }))
    }

    fn check_compat(p: &str, kind: WebBackendKind, llm: LlmFacts<'_>) -> crate::Result<()> {
        match kind {
            WebBackendKind::Anthropic if llm.provider != "anthropic" => Err(crate::Error::Internal(format!(
                "{p}_PROVIDER=anthropic requires LLM_PROVIDER=anthropic (got {:?})",
                llm.provider
            ))),
            WebBackendKind::OpenRouter if !is_openrouter_base_url(llm.base_url) => {
                Err(crate::Error::Internal(format!(
                    "{p}_PROVIDER=openrouter requires LLM_BASE_URL to point at openrouter.ai (got {:?})",
                    llm.base_url
                )))
            }
            _ => Ok(()),
        }
    }

    /// Startup validation: both tools resolve (see [`resolve`](Self::resolve)),
    /// so an incompatible backend/LLM combination fails here with a message
    /// naming the variables instead of a 400 at runtime. Returns the resolved
    /// pair `(search, fetch)`.
    pub fn validate(&self, llm: LlmFacts<'_>) -> crate::Result<(ResolvedBackend, ResolvedBackend)> {
        if !self.invalid_caps.is_empty() {
            return Err(crate::Error::Internal(format!(
                "invalid web tool setting(s): {} (caps must be non-negative integers; domain lists \
                 must be comma-separated bare domain names)",
                self.invalid_caps.join(", ")
            )));
        }
        Ok((
            self.resolve(WebToolKind::Search, llm)?,
            self.resolve(WebToolKind::Fetch, llm)?,
        ))
    }
}

/// Outcome of resolving one tool's backend.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedBackend {
    /// Tool is on, served by this backend.
    Enabled(WebBackendConfig),
    /// Tool is off; the reason is for the startup log.
    Disabled(String),
    /// Tool is off because its configuration is incomplete (for example a key set
    /// without a provider). Reported as a warning, mirroring the LLM provider's
    /// partial-config handling; the server still starts.
    Incomplete(String),
}

impl ResolvedBackend {
    /// The backend config when enabled.
    pub fn enabled(&self) -> Option<&WebBackendConfig> {
        match self {
            Self::Enabled(c) => Some(c),
            Self::Disabled(_) | Self::Incomplete(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(vars: &[(&str, &str)]) -> WebToolsSettings {
        let map: std::collections::HashMap<String, String> =
            vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        WebToolsSettings::from_lookup(|k| map.get(k.as_str()).cloned())
    }
    const ANTHROPIC: LlmFacts<'static> = LlmFacts { provider: "anthropic", base_url: None };
    const OPENAI: LlmFacts<'static> = LlmFacts { provider: "openai", base_url: None };

    #[test]
    fn unconfigured_means_tools_absent_and_configured_means_present() {
        let (search, fetch) = settings(&[]).validate(ANTHROPIC).unwrap();
        for r in [search, fetch] {
            assert_eq!(r, ResolvedBackend::Disabled(r_reason(&r)));
            assert!(r.enabled().is_none());
        }
        let (search, fetch) = settings(&[("WEB_SEARCH_PROVIDER", "anthropic"), ("WEB_FETCH_PROVIDER", "anthropic")])
            .validate(ANTHROPIC).unwrap();
        assert!(search.enabled().is_some() && fetch.enabled().is_some());
    }

    fn r_reason(r: &ResolvedBackend) -> String {
        match r {
            ResolvedBackend::Disabled(s) | ResolvedBackend::Incomplete(s) => s.clone(),
            ResolvedBackend::Enabled(_) => String::new(),
        }
    }

    #[test]
    fn explicit_incompatible_combos_fail_loudly() {
        let err = settings(&[("WEB_SEARCH_PROVIDER", "anthropic")]).validate(OPENAI).unwrap_err();
        assert!(err.to_string().contains("WEB_SEARCH_PROVIDER=anthropic requires LLM_PROVIDER=anthropic"));
        let err = settings(&[("WEB_FETCH_PROVIDER", "openrouter")]).validate(ANTHROPIC).unwrap_err();
        assert!(err.to_string().contains("openrouter.ai"));
    }

    #[test]
    fn openrouter_requires_openrouter_base_url() {
        let or = LlmFacts { provider: "openai", base_url: Some("https://openrouter.ai/api/v1") };
        let (s, _) = settings(&[("WEB_SEARCH_PROVIDER", "OpenRouter")]).validate(or).unwrap();
        assert_eq!(s.enabled().unwrap().kind, WebBackendKind::OpenRouter);
        let spoof = LlmFacts { provider: "openai", base_url: Some("https://evil.example/openrouter.ai") };
        assert!(settings(&[("WEB_SEARCH_PROVIDER", "openrouter")]).validate(spoof).is_err());
    }

    #[test]
    fn kyomi_executed_backend_needs_key_and_switching_is_config_only() {
        // A provider without its key is a warning with the tool absent, like the other
        // partial configurations; it does not stop the server.
        let (search, fetch) = settings(&[("WEB_SEARCH_PROVIDER", "tavily")]).validate(OPENAI).unwrap();
        match &search {
            ResolvedBackend::Incomplete(m) => assert!(m.contains("WEB_SEARCH_API_KEY"), "{m}"),
            other => panic!("expected incomplete, got {other:?}"),
        }
        assert!(search.enabled().is_none());
        assert!(matches!(fetch, ResolvedBackend::Disabled(_)));
        let s = settings(&[("WEB_SEARCH_PROVIDER", "tavily"), ("WEB_SEARCH_API_KEY", "k")]);
        assert_eq!(s.resolve(WebToolKind::Search, OPENAI).unwrap().enabled().unwrap().kind, WebBackendKind::Tavily);
        let s = settings(&[("WEB_SEARCH_PROVIDER", "linkup"), ("WEB_SEARCH_API_KEY", "k")]);
        assert_eq!(s.resolve(WebToolKind::Search, OPENAI).unwrap().enabled().unwrap().kind, WebBackendKind::Linkup);
    }

    #[test]
    fn partial_config_key_without_provider_is_a_warning_with_the_tool_absent() {
        let (search, fetch) = settings(&[("WEB_SEARCH_API_KEY", "k")]).validate(ANTHROPIC).unwrap();
        assert!(search.enabled().is_none());
        match &search {
            ResolvedBackend::Incomplete(m) => assert!(m.contains("WEB_SEARCH_PROVIDER is not"), "{m}"),
            other => panic!("expected incomplete, got {other:?}"),
        }
        assert!(matches!(fetch, ResolvedBackend::Disabled(_)), "the other tool is unaffected");
        assert!(matches!(
            settings(&[("WEB_FETCH_BASE_URL", "https://x.example")]).resolve(WebToolKind::Fetch, ANTHROPIC).unwrap(),
            ResolvedBackend::Incomplete(_)
        ));
    }

    #[test]
    fn fetch_domain_lists_are_parsed_and_only_reach_the_fetch_backend() {
        let s = settings(&[
            ("WEB_FETCH_PROVIDER", "builtin"),
            ("WEB_SEARCH_PROVIDER", "anthropic"),
            ("WEB_FETCH_ALLOWED_DOMAINS", " Example.com, *.Docs.rs ,, .rust-lang.org"),
            ("WEB_FETCH_BLOCKED_DOMAINS", "evil.example"),
        ]);
        let fetch = s.resolve(WebToolKind::Fetch, ANTHROPIC).unwrap();
        let fetch = fetch.enabled().unwrap();
        assert_eq!(fetch.allowed_domains, ["example.com", "docs.rs", "rust-lang.org"]);
        assert_eq!(fetch.blocked_domains, ["evil.example"]);
        let search = s.resolve(WebToolKind::Search, ANTHROPIC).unwrap();
        assert!(search.enabled().unwrap().allowed_domains.is_empty());
    }

    #[test]
    fn domain_lists_are_normalised_and_unmatchable_entries_fail_validation() {
        let ok = settings(&[("WEB_FETCH_PROVIDER", "builtin"), ("WEB_FETCH_BLOCKED_DOMAINS", "bücher.de, Evil.COM., *.sub.example.org")]);
        assert_eq!(ok.fetch_blocked_domains, ["xn--bcher-kva.de", "evil.com", "sub.example.org"]);
        assert!(ok.validate(ANTHROPIC).is_ok());
        for bad in ["https://evil.com", "evil.com:8080", "evil.com/path", "ev il.com", "a*b.com", ",", " , "] {
            let s = settings(&[("WEB_FETCH_PROVIDER", "builtin"), ("WEB_FETCH_BLOCKED_DOMAINS", bad)]);
            let err = s.validate(ANTHROPIC).unwrap_err().to_string();
            assert!(err.contains("WEB_FETCH_BLOCKED_DOMAINS"), "{bad:?}: {err}");
        }
        // An allow list that parsed to nothing would mean "allow everything": rejected.
        let s = settings(&[("WEB_FETCH_ALLOWED_DOMAINS", ",")]);
        assert!(s.validate(ANTHROPIC).unwrap_err().to_string().contains("WEB_FETCH_ALLOWED_DOMAINS"));
    }

    #[test]
    fn none_disables_and_search_rejects_builtin() {
        let (s, f) = settings(&[("WEB_SEARCH_PROVIDER", "none"), ("WEB_FETCH_PROVIDER", "builtin")])
            .validate(OPENAI).unwrap();
        assert_eq!(s, ResolvedBackend::Disabled("WEB_SEARCH_PROVIDER=none".into()));
        assert_eq!(f.enabled().unwrap().kind, WebBackendKind::Builtin);
        assert!(settings(&[("WEB_SEARCH_PROVIDER", "builtin")]).validate(ANTHROPIC).is_err());
    }

    #[test]
    fn options_are_an_opaque_json_object() {
        let s = settings(&[("WEB_SEARCH_PROVIDER", "anthropic"), ("WEB_SEARCH_OPTIONS", r#"{"max_uses":3,"engine":"whatever"}"#)]);
        let cfg = s.resolve(WebToolKind::Search, ANTHROPIC).unwrap();
        assert_eq!(cfg.enabled().unwrap().options["max_uses"], 3);
        assert!(settings(&[("WEB_SEARCH_PROVIDER", "anthropic"), ("WEB_SEARCH_OPTIONS", "[1]")]).validate(ANTHROPIC).is_err());
    }

    #[test]
    fn workspace_override_replaces_the_instance_entry_wholesale() {
        let instance = settings(&[("WEB_SEARCH_PROVIDER", "tavily"), ("WEB_SEARCH_API_KEY", "instance-key")]);
        let ws = WebBackendSettings { provider: Some("linkup".into()), api_key: Some("ws-key".into()), ..Default::default() };
        let merged = instance.with_workspace_override(Some(ws), None);
        let cfg = merged.resolve(WebToolKind::Search, OPENAI).unwrap();
        let cfg = cfg.enabled().unwrap();
        assert_eq!((cfg.kind, cfg.api_key.as_deref()), (WebBackendKind::Linkup, Some("ws-key")));
        // Untouched tool keeps the instance setting.
        assert_eq!(merged.search.api_key.as_deref(), Some("ws-key"));
        assert_eq!(instance.search.api_key.as_deref(), Some("instance-key"));
    }

    #[test]
    fn workspace_can_enable_a_backend_the_instance_has_none_for() {
        let instance = settings(&[]);
        assert!(instance.resolve(WebToolKind::Fetch, OPENAI).unwrap().enabled().is_none());
        let ws = WebBackendSettings { provider: Some("builtin".into()), ..Default::default() };
        let merged = instance.with_workspace_override(None, Some(ws));
        assert!(merged.resolve(WebToolKind::Fetch, OPENAI).unwrap().enabled().is_some());
    }

    #[test]
    fn a_mistyped_cap_fails_validation_instead_of_silently_using_the_default() {
        let err = settings(&[("WEB_TOOLS_WORKSPACE_MONTHLY_CAP", "2OO")]).validate(ANTHROPIC).unwrap_err();
        assert!(err.to_string().contains("WEB_TOOLS_WORKSPACE_MONTHLY_CAP"));
    }

    #[test]
    fn workspace_override_ignores_base_url_and_disabled_turns_both_tools_off() {
        let ws = WebBackendSettings {
            provider: Some("tavily".into()),
            api_key: Some("k".into()),
            base_url: Some("http://169.254.169.254/".into()),
            options: None,
        };
        let merged = settings(&[]).with_workspace_override(Some(ws), None);
        assert_eq!(merged.search.base_url, None);
        let off = merged.disabled();
        assert!(off.resolve(WebToolKind::Search, ANTHROPIC).unwrap().enabled().is_none());
        assert!(off.resolve(WebToolKind::Fetch, ANTHROPIC).unwrap().enabled().is_none());
        assert_eq!(off.caps, merged.caps);
    }

    #[test]
    fn caps_default_to_confirmed_values_and_are_overridable() {
        let d = settings(&[]);
        assert_eq!(d.caps, WebCaps { per_turn_search: 5, per_turn_fetch: 5, workspace_monthly: 200, global_monthly: 1000 });
        assert!(!d.in_unattended_runs);
        let o = settings(&[("WEB_TOOLS_WORKSPACE_MONTHLY_CAP", "7"), ("WEB_TOOLS_UNATTENDED", "true")]);
        assert_eq!(o.caps.workspace_monthly, 7);
        assert!(o.in_unattended_runs);
    }
}
