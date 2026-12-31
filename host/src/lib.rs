mod activity;
mod audit;
mod component;
mod filesystem;
pub mod inspect;
pub mod install;
mod linking;
pub mod probe;
pub mod review;
mod transcript;
pub mod version;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};
use std::time::Duration;
use tracing::{Instrument, instrument::WithSubscriber};

use tokio::sync::{Mutex, mpsc, oneshot};
use wasmtime::component::{
    Component, FutureConsumer, Lift, Linker, ResourceTable, Source, StreamConsumer, StreamResult,
};
use wasmtime::{
    Cache, Config, Engine, Error, ResourceLimiter, Result, Store, StoreContextMut, StoreLimits,
    StoreLimitsBuilder, bail,
};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView};

// Scoped in their own modules so each world's generated types (all under
// the `local:agent` package, since wit_bindgen requires one package per
// directory) don't collide.
mod tool_guest {
    wasmtime::component::bindgen!({
        world: "tool-guest",
        path: "../wit",
        exports: { default: async },
    });
}
use tool_guest::exports::local::agent::tool_api::ToolDescription;

// Its bindings own the conversation types the turn loop builds requests from.
mod provider_guest {
    wasmtime::component::bindgen!({
        world: "provider-guest",
        path: "../wit",
    });
}
use provider_guest::exports::local::agent::provider_api::ToolDefinition;
use provider_guest::local::agent::messages::{ContentBlock, Message, Role, ToolResultBlock};
use provider_guest::local::agent::types::{ChatError, ChatRequest, ChatResponse, ChatStream};

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ZaunConfig {
    /// Model providers by name; agent definitions pick one with `provider`.
    #[serde(default)]
    providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    tools: BTreeMap<String, ComponentConfig>,
    /// Named agent definitions, each picking from the providers and tools.
    /// Must include `default`.
    #[serde(default)]
    agents: BTreeMap<String, AgentConfig>,
}

/// One `[agents.<name>]` table.
#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentConfig {
    /// A `[providers.<name>]` key.
    provider: String,
    /// Overrides the provider's `model`.
    model: Option<String>,
    /// Tools by their configured table keys. Omitted means none.
    #[serde(default)]
    tools: Vec<String>,
    /// The system prompt sent with each model request; without one,
    /// `DEFAULT_SYSTEM_PROMPT`.
    system_prompt: Option<String>,
    /// Starts each prompt with the date, in the host's time zone.
    #[serde(default)]
    include_date: bool,
    /// The most tokens one model reply may use, hidden reasoning included;
    /// `DEFAULT_MAX_TOKENS` if omitted.
    max_tokens: Option<u32>,
    /// The most model requests one turn may make before it's given up.
    /// Omitted means no limit beyond the run's deadline.
    max_model_calls: Option<u32>,
}

/// A definition resolved against the top-level config.
struct AgentDefinition {
    /// The `[providers.<name>]` key `provider` came from.
    provider_name: String,
    provider: ProviderConfig,
    tools: BTreeMap<String, ComponentConfig>,
    system_prompt: Option<String>,
    include_date: bool,
    max_tokens: u32,
    max_model_calls: Option<u32>,
}

impl AgentDefinition {
    /// Always set: `resolve_agents` rejects definitions without a model.
    fn model(&self) -> &str {
        self.provider.model.as_deref().unwrap_or_default()
    }
}

/// The name of the definition used when a run doesn't pick one.
pub const DEFAULT_AGENT: &str = "default";

/// What an agent definition runs with, for clients to show.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AgentInfo {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub tools: Vec<String>,
    pub max_tokens: u32,
    pub max_model_calls: Option<u32>,
    /// Its current `version::AgentVersion` id.
    #[serde(default)]
    pub version: String,
    /// A one-line summary of what each of `tools` can reach, by tool name;
    /// see `inspect::Capabilities::summary`.
    #[serde(default)]
    pub tool_access: BTreeMap<String, String>,
}

/// Tool and provider table keys: what agent definitions refer to them by.
/// Tool names are also what the model calls them.
fn validate_table_key(kind: &str, name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        bail!("invalid {kind} name '{name}': use 1–64 letters, digits, '-' or '_'");
    }
    Ok(())
}

/// Resolve agents' provider and tool selections using the names declared in the config.
fn resolve_agents(config: &ZaunConfig) -> Result<BTreeMap<String, AgentDefinition>> {
    for name in config.tools.keys() {
        validate_table_key("tool", name)?;
    }
    for name in config.providers.keys() {
        validate_table_key("provider", name)?;
    }
    if !config.agents.contains_key(DEFAULT_AGENT) {
        bail!("no [agents.{DEFAULT_AGENT}]: runs that don't name an agent use it");
    }
    let mut agents = BTreeMap::new();
    for (name, agent) in &config.agents {
        validate_name("agent name", name)?;
        if agent.max_tokens == Some(0) || agent.max_model_calls == Some(0) {
            bail!("agent '{name}': `max_tokens` and `max_model_calls` must be at least 1");
        }
        if agent
            .system_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.trim().is_empty())
        {
            bail!("agent '{name}': `system_prompt` is empty; leave it out to use the default");
        }
        let mut provider = config
            .providers
            .get(&agent.provider)
            .ok_or_else(|| {
                Error::msg(format!(
                    "agent '{name}': no provider named '{}'",
                    agent.provider
                ))
            })?
            .clone();
        if let Some(model) = &agent.model {
            provider.model = Some(model.clone());
        }
        if provider.model.is_none() {
            bail!(
                "agent '{name}': no model; set `model` on it or on [providers.{}]",
                agent.provider
            );
        }
        let tools = agent
            .tools
            .iter()
            .map(|tool| match config.tools.get(tool) {
                Some(component) => Ok((tool.clone(), component.clone())),
                None => Err(Error::msg(format!(
                    "agent '{name}': no tool named '{tool}'"
                ))),
            })
            .collect::<Result<_>>()?;
        agents.insert(
            name.clone(),
            AgentDefinition {
                provider_name: agent.provider.clone(),
                provider,
                tools,
                system_prompt: agent.system_prompt.clone(),
                include_date: agent.include_date,
                max_tokens: agent.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
                max_model_calls: agent.max_model_calls,
            },
        );
    }
    Ok(agents)
}

#[derive(Clone, serde::Deserialize)]
struct ProviderConfig {
    /// The model agents using this provider get, unless they set their own.
    model: Option<String>,
    #[serde(flatten)]
    component: ComponentConfig,
}

/// A sandboxed component with network access: a provider or a tool.
#[derive(Clone, serde::Deserialize)]
struct ComponentConfig {
    path: String,
    /// The component file's expected SHA-256, as hex, optionally after
    /// `sha256:`. If set, the
    /// daemon refuses to start when the file's bytes don't match, so a file
    /// replaced on disk can't silently change what runs.
    sha256: Option<String>,
    /// The release the file was installed from, e.g.
    /// `ghcr.io/owner/tool:1.0.0`. Only a label: `sha256` says what runs.
    source: Option<String>,
    #[serde(default)]
    allowed_hosts: Vec<String>,
    /// Where the host sends this component's requests instead of to its one
    /// allowed host, e.g. a gateway that holds the API key. The component
    /// isn't told, and can only reach paths under this URL's.
    base_url: Option<String>,
    /// Headers the host adds to this component's outbound HTTPS requests,
    /// e.g. credentials. Values may reference env vars as `${NAME}`, which
    /// are resolved by the host -- the component itself never sees them.
    #[serde(default)]
    headers: BTreeMap<String, HeaderConfig>,
    /// A directory on the host the component can read, mounted as its `/`.
    /// Read-only, and must already exist, unless `dir_writable` is set, here
    /// or on another of the agent's tools with the same `dir`. May reference
    /// env vars like `headers` values can.
    dir: Option<String>,
    /// Let the component change, add and delete things in `dir` too, which
    /// is created if it doesn't exist.
    #[serde(default)]
    dir_writable: bool,
    /// Tools only: how long one call may run, in seconds, before it's cut
    /// off and the model gets a "timed out" error. Without one, a call can
    /// run forever.
    timeout_secs: Option<u64>,
    /// Cap on the component's memory, in MiB; `DEFAULT_MAX_MEMORY_MB` if
    /// omitted. Past it, growing memory fails inside the component (e.g.
    /// Python's `MemoryError`).
    max_memory_mb: Option<u64>,
    /// Tools only: give every call a new instance, so nothing carries over
    /// between calls and a call that's cut off doesn't break the tool.
    #[serde(default)]
    fresh_per_call: bool,
    /// Tools only: input fields the host sets on every call, e.g. an email's
    /// recipient. The model isn't offered them and can't override them.
    #[serde(default)]
    fixed_input: BTreeMap<String, serde_json::Value>,
}

/// A header's value and the hosts it's sent to. `hosts` is required, even
/// when it just repeats a single allowed host, so adding a host to
/// `allowed_hosts` later never silently starts sending it credentials.
#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderConfig {
    value: String,
    hosts: Vec<String>,
}

fn load_config(path: &str) -> Result<ZaunConfig> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::msg(format!("reading config {path}: {e}")))?;
    let mut config: ZaunConfig =
        toml::from_str(&text).map_err(|e| Error::msg(format!("parsing config {path}: {e}")))?;
    expand_config(&mut config)?;
    Ok(config)
}

/// Resolves env vars once; runs use the daemon's startup configuration.
fn expand_config(config: &mut ZaunConfig) -> Result<()> {
    for (entry, component) in config
        .providers
        .iter_mut()
        .map(|(name, provider)| (format!("[providers.{name}]"), &mut provider.component))
        .chain(
            config
                .tools
                .iter_mut()
                .map(|(name, tool)| (format!("[tools.{name}]"), tool)),
        )
    {
        for (name, header) in &mut component.headers {
            header.value = expand_env(&header.value)
                .map_err(|e| Error::msg(format!("{entry}: header '{name}': {e}")))?;
        }
        if let Some(dir) = &mut component.dir {
            *dir = expand_env(dir).map_err(|e| Error::msg(format!("{entry}: dir: {e}")))?;
        }
    }
    Ok(())
}

/// Replaces every `${NAME}` in `template` with the value of env var `NAME`.
fn expand_env(template: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        let end = rest[start..]
            .find('}')
            .ok_or_else(|| Error::msg(format!("unterminated ${{ in '{template}'")))?;
        let name = &rest[start + 2..start + end];
        let value = env::var(name)
            .map_err(|_| Error::msg(format!("environment variable {name} is not set")))?;
        out.push_str(&rest[..start]);
        out.push_str(&value);
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// How often the engine's epoch advances; the precision of `timeout_secs`.
const EPOCH_TICK: Duration = Duration::from_millis(10);

/// The most of a tool's result (or error) passed on to the model, in bytes.
/// Enforced here rather than in the tool, so a tool running untrusted code
/// (like the python one) can't get around it to flood the model's context.
const MAX_TOOL_OUTPUT: usize = 64 * 1024;

/// `output`, cut to at most `MAX_TOOL_OUTPUT` bytes plus a note saying so.
fn cap_tool_output(mut output: String) -> String {
    if output.len() <= MAX_TOOL_OUTPUT {
        return output;
    }
    let total = output.len();
    let mut end = MAX_TOOL_OUTPUT;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    output.truncate(end);
    output.push_str(&format!("\n... [cut by host: {} more bytes]", total - end));
    output
}

/// A component's parsed `base_url`.
struct BaseUrl {
    scheme: http::uri::Scheme,
    authority: http::uri::Authority,
    /// Without a trailing slash, so a request's path can follow it.
    path: String,
}

impl BaseUrl {
    fn parse(url: &str) -> Result<Self> {
        let invalid = |why: &str| Error::msg(format!("base_url '{url}' {why}"));
        let uri: http::Uri = url
            .parse()
            .map_err(|e| invalid(&format!("isn't a URL: {e}")))?;
        let parts = uri.into_parts();
        let (Some(scheme), Some(authority)) = (parts.scheme, parts.authority) else {
            return Err(invalid("must start with http:// or https:// and a host"));
        };
        // It's shown to clients and kept in agent versions, so don't let it
        // hold a password. The message leaves it out for the same reason.
        if authority.as_str().contains('@') {
            bail!("base_url must not contain a username or password");
        }
        if scheme != http::uri::Scheme::HTTP && scheme != http::uri::Scheme::HTTPS {
            return Err(invalid("must be http or https"));
        }
        if url.contains(['?', '#']) {
            return Err(invalid("must not have a query or fragment"));
        }
        let path = parts.path_and_query.map_or(String::new(), |path| {
            path.path().trim_end_matches('/').to_string()
        });
        if has_dot_segment(&path) {
            return Err(invalid("must not have '.' or '..' in its path"));
        }
        Ok(Self {
            scheme,
            authority,
            path,
        })
    }

    fn host(&self) -> String {
        self.authority.host().to_lowercase()
    }

    /// Points `request` at the same path and query under this URL. Fails if
    /// its path could lead back out from under it.
    fn redirect<B>(&self, request: &mut http::Request<B>) -> Result<()> {
        let uri = request.uri();
        if has_dot_segment(uri.path()) {
            bail!("the path has a '.' or '..' segment");
        }
        let target = uri.path_and_query().map_or("/", |path| path.as_str());
        // A path can be empty before its query, as in `https://host?q`.
        let slash = if target.starts_with('/') { "" } else { "/" };
        let uri = http::Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(format!("{}{slash}{target}", self.path))
            .build()?;
        let host = http::HeaderValue::from_str(self.authority.as_str())?;
        *request.uri_mut() = uri;
        request.headers_mut().insert(http::header::HOST, host);
        Ok(())
    }
}

/// Whether a server could read `path` as having a `.` or `..` segment,
/// counting backslashes as slashes and undoing percent-encoding, however
/// many times it was applied.
fn has_dot_segment(path: &str) -> bool {
    let mut path = path.to_ascii_lowercase();
    loop {
        let decoded = path
            .replace("%2e", ".")
            .replace("%2f", "/")
            .replace("%5c", "\\")
            .replace("%25", "%");
        if decoded == path {
            break;
        }
        path = decoded;
    }
    path.split(['/', '\\'])
        .any(|segment| segment == "." || segment == "..")
}

struct InjectedHeader {
    name: http::HeaderName,
    value: http::HeaderValue,
    hosts: HashSet<String>,
}

/// Rejects any outbound request whose host isn't on this component's own
/// allow-list, before it ever reaches the real network, and adds its
/// configured headers (credentials) to the ones that are allowed.
struct SandboxHooks {
    component: String,
    allowed_hosts: HashSet<String>,
    base_url: Option<BaseUrl>,
    headers: Vec<InjectedHeader>,
    audit: SandboxAudit,
}

/// Which component a sandbox's audit records name, and the session's audit
/// trail they go into.
#[derive(Clone)]
struct SandboxAudit {
    id: Arc<audit::ComponentId>,
    cell: audit::AuditCell,
}

impl SandboxAudit {
    fn new(
        kind: &'static str,
        name: &str,
        digest: Option<String>,
        cell: &audit::AuditCell,
    ) -> Self {
        Self {
            id: Arc::new(audit::ComponentId {
                kind,
                name: name.to_string(),
                digest,
            }),
            cell: cell.clone(),
        }
    }
}

impl SandboxHooks {
    fn new(config: &ComponentConfig) -> Result<Self> {
        let allowed_hosts: HashSet<String> = config
            .allowed_hosts
            .iter()
            .map(|h| h.to_lowercase())
            .collect();

        let base_url = config.base_url.as_deref().map(BaseUrl::parse).transpose()?;
        // With more, requests to different hosts would end up at one.
        if base_url.is_some() && allowed_hosts.len() != 1 {
            bail!("base_url needs exactly one host in allowed_hosts");
        }

        let mut headers = Vec::new();
        for (name, header) in &config.headers {
            let context = |e: &dyn std::fmt::Display| Error::msg(format!("header '{name}': {e}"));
            let hosts: HashSet<String> = header.hosts.iter().map(|h| h.to_lowercase()).collect();
            // Either would silently mean the header is never sent.
            if hosts.is_empty() {
                return Err(context(&"`hosts` is empty"));
            }
            if let Some(base) = &base_url {
                // Requests go to `base_url`, so a header has to name its host:
                // setting `base_url` never redirects a credential by itself.
                if let Some(host) = hosts.iter().find(|h| **h != base.host()) {
                    return Err(context(&format!(
                        "host '{host}' is not base_url's host, where requests are sent"
                    )));
                }
                if base.scheme != http::uri::Scheme::HTTPS {
                    return Err(context(&"headers are never sent to a plain http base_url"));
                }
            } else if let Some(host) = hosts.iter().find(|h| !allowed_hosts.contains(*h)) {
                return Err(context(&format!("host '{host}' is not in allowed_hosts")));
            }
            let name = http::HeaderName::try_from(name.as_str()).map_err(|e| context(&e))?;
            let mut value =
                http::HeaderValue::try_from(header.value.as_str()).map_err(|e| context(&e))?;
            value.set_sensitive(true);
            headers.push(InjectedHeader { name, value, hosts });
        }

        Ok(Self {
            component: config.path.clone(),
            allowed_hosts,
            base_url,
            headers,
            // Outside a turn's trail until `sandbox_store` names it.
            audit: SandboxAudit::new("component", &config.path, None, &Default::default()),
        })
    }

    /// Adds the configured headers that apply to `request`, which must
    /// already have passed the allow-list check and been pointed at `host`,
    /// where it's really going. Overwrites any same-named
    /// header the guest set itself, so a component can't substitute its own
    /// credentials for the host's. Returns how many were added and how many
    /// were held back because the request isn't HTTPS.
    fn add_headers<B>(&self, request: &mut http::Request<B>, host: &str) -> (usize, usize) {
        let (mut added, mut withheld) = (0, 0);
        // Never put credentials on a plain-text request, even to an allowed
        // host -- the component doesn't get to downgrade the connection.
        let https = request.uri().scheme() == Some(&http::uri::Scheme::HTTPS);
        for header in &self.headers {
            if !header.hosts.contains(host) {
                continue;
            }
            if !https {
                tracing::warn!(component = ?self.component, host = ?host, "credential injection skipped for plain HTTP");
                withheld += 1;
                continue;
            }
            request
                .headers_mut()
                .insert(header.name.clone(), header.value.clone());
            added += 1;
        }
        (added, withheld)
    }
}

impl WasiHttpHooks for SandboxHooks {
    fn send_request(
        &mut self,
        mut request: http::Request<wasmtime_wasi_http::WasiBody>,
        options: Option<wasmtime_wasi_http::RequestOptions>,
        fut: Box<dyn std::future::Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send>,
    ) -> Box<
        dyn std::future::Future<
                Output = Result<
                    (
                        http::Response<wasmtime_wasi_http::WasiBody>,
                        Box<
                            dyn std::future::Future<Output = Result<(), wasmtime_wasi_http::Error>>
                                + Send,
                        >,
                    ),
                    wasmtime_wasi_http::Error,
                >,
            > + Send,
    > {
        let host = request
            .uri()
            .host()
            .map(str::to_lowercase)
            .unwrap_or_default();
        let ticket = self.audit.cell.reserve(&self.audit.id, "http.request");
        let allowed = ticket.is_some() && self.allowed_hosts.contains(&host);
        let span = tracing::info_span!("outbound_http", request_id = activity::next_id(),
            component = ?self.component, method = ?request.method(),
            scheme = ?request.uri().scheme_str().unwrap_or(""), host = ?host,
            port = request.uri().port_u16());
        let guard = activity::Activity::new(span.clone(), "http");
        tracing::info!(parent: &span, allowed, "network policy");
        let mut ticket = ticket.map(|mut ticket| {
            ticket.field("method", request.method().as_str());
            ticket.field("scheme", request.uri().scheme_str().unwrap_or(""));
            ticket.field("host", host.as_str());
            ticket.field("port", request.uri().port_u16());
            ticket
        });
        if !allowed {
            drop(fut);
            // Recorded now rather than when the returned future runs: a guest
            // can drop that future unpolled, and the dropped ticket would then
            // record an allowed, interrupted request instead of a denial.
            guard.finish("denied", 0, None);
            // No ticket means the turn is out of audit slots, and an
            // unrecorded request is refused like one off the list.
            if let Some(ticket) = ticket {
                ticket.finish(audit::Decision::Denied, "not_allowed_host");
            }
            return Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) });
        }
        let mut sent_to = host;
        if let Some(base) = &self.base_url {
            if base.redirect(&mut request).is_err() {
                drop(fut);
                guard.finish("denied", 0, None);
                if let Some(ticket) = ticket {
                    ticket.finish(audit::Decision::Denied, "path_outside_base_url");
                }
                return Box::new(async { Err(wasmtime_wasi_http::Error::HttpRequestDenied) });
            }
            sent_to = base.host();
            tracing::info!(parent: &span, sent_to = ?sent_to, "redirected to base_url");
            if let Some(ticket) = &mut ticket {
                ticket.field("sent_to", format!("{}://{}", base.scheme, base.authority));
            }
        }
        let (added, withheld) = self.add_headers(&mut request, &sent_to);
        if let Some(ticket) = &mut ticket {
            // Counts only: which headers and their values stay out of the record.
            ticket.field("credentials_added", added);
            ticket.field("credentials_withheld", withheld);
        }
        let ticket = ticket.expect("allowed requests have a ticket");
        let io_span = span.clone();
        Box::new(
            async move {
                use http_body_util::BodyExt;
                let (res, io) =
                    match wasmtime_wasi_http::default_send_request(request, options).await {
                        Ok(response) => response,
                        Err(error) => {
                            guard.finish("transport_error", 0, None);
                            ticket.finish(audit::Decision::Allowed, "transport_error");
                            return Err(error);
                        }
                    };
                guard.finish("headers_received", 0, Some(res.status().as_u16()));
                let mut ticket = ticket;
                ticket.field("status", res.status().as_u16());
                ticket.finish(audit::Decision::Allowed, "response");
                let io: Box<
                    dyn std::future::Future<Output = Result<(), wasmtime_wasi_http::Error>> + Send,
                > = Box::new(io.instrument(io_span).with_current_subscriber());
                Ok((res.map(BodyExt::boxed_unsync), io))
            }
            .instrument(span)
            .with_current_subscriber(),
        )
    }
}

struct SandboxState {
    wasi: WasiCtx,
    http_ctx: WasiHttpCtx,
    table: ResourceTable,
    hooks: SandboxHooks,
    limits: AuditedLimits,
    /// Whether the mounted `dir` is writable, for telling which way a
    /// refused file operation broke the mount.
    dir_writable: bool,
}

/// A store's memory and table caps, recording each time one turns down a
/// guest's request to grow.
struct AuditedLimits {
    limits: StoreLimits,
    audit: SandboxAudit,
}

impl AuditedLimits {
    fn record(&self, action: &'static str, desired: usize, granted: bool) {
        if !granted {
            let fields = serde_json::Map::from_iter([("desired".into(), desired.into())]);
            self.audit.cell.note(
                &self.audit.id,
                action,
                audit::Decision::Denied,
                "limit_exceeded",
                fields,
            );
        }
    }
}

impl ResourceLimiter for AuditedLimits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool> {
        let granted = self.limits.memory_growing(current, desired, maximum)?;
        self.record("limit.memory", desired, granted);
        Ok(granted)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool> {
        let granted = self.limits.table_growing(current, desired, maximum)?;
        self.record("limit.table", desired, granted);
        Ok(granted)
    }
}

impl wasmtime_wasi_io::IoView for SandboxState {
    fn table(&mut self) -> &mut ResourceTable {
        &mut self.table
    }
}

impl WasiView for SandboxState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for SandboxState {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http_ctx,
            table: &mut self.table,
            hooks: &mut self.hooks,
        }
    }
}

/// Loads a provider or tool component, linking only the WASI its config
/// grants (see `linking`), with its outbound requests restricted to its own
/// allow-list.
fn load_sandboxed(
    runtime: &Runtime,
    config: &ComponentConfig,
    audit: &SandboxAudit,
) -> Result<(Component, Linker<SandboxState>, Store<SandboxState>)> {
    let component = runtime.component(&config.path)?;

    let mut linker = Linker::<SandboxState>::new(&runtime.engine);
    linking::link(&runtime.engine, &mut linker, &component, config)?;

    Ok((
        component,
        linker,
        sandbox_store(&runtime.engine, config, audit)?,
    ))
}

/// The host directory `config` mounts as the component's `/`, if any, and
/// with what access. A writable one is created if it doesn't exist yet; a
/// read-only one has to exist already, as an empty one would be no use.
fn mounted_dir(config: &ComponentConfig) -> Result<Option<(String, FsPerms)>> {
    let context = |e: &dyn std::fmt::Display| Error::msg(format!("dir for {}: {e}", config.path));
    let Some(dir) = &config.dir else {
        if config.dir_writable {
            return Err(context(&"dir_writable is set, but there's no dir"));
        }
        return Ok(None);
    };
    let dir = dir.clone();
    if config.dir_writable {
        std::fs::create_dir_all(&dir).map_err(|e| context(&format!("creating {dir}: {e}")))?;
        return Ok(Some((dir, FsPerms::ReadWrite)));
    }
    if !std::path::Path::new(&dir).is_dir() {
        return Err(context(&format!(
            "{dir} doesn't exist (a read-only dir isn't created; set dir_writable = true \
             if the component should be able to write to it)"
        )));
    }
    Ok(Some((dir, FsPerms::ReadOnly)))
}

/// What a tool's description should say about its `dir`, which the tool
/// can't describe itself: whether it has one and can write to it is host
/// config, not something the tool knows.
fn dir_note(config: &ComponentConfig) -> Option<&'static str> {
    config.dir.as_ref()?;
    Some(if config.dir_writable {
        "Files under / can be read and written, and stay there between calls."
    } else {
        "Files under / can be read, but nothing there can be written, changed or \
         deleted."
    })
}

/// A component's memory cap when its config doesn't set one. Without any,
/// each instance could grow to 4 GiB, the most a 32-bit memory can address.
pub const DEFAULT_MAX_MEMORY_MB: u64 = 512;

/// The memory cap a component's stores get.
fn memory_cap_mb(config: &ComponentConfig) -> u64 {
    config.max_memory_mb.unwrap_or(DEFAULT_MAX_MEMORY_MB)
}

/// A new store for a provider or tool from `config`: its own WASI context,
/// `wasi:http` allow-list and memory cap.
fn sandbox_store(
    engine: &Engine,
    config: &ComponentConfig,
    audit: &SandboxAudit,
) -> Result<Store<SandboxState>> {
    // The mounted dir is the whole of a guest's filesystem access: WASI
    // checks each file operation against it, so its mount is what's recorded.
    let mut ticket = audit.cell.reserve(&audit.id, "sandbox.create");
    let mut wasi = WasiCtx::builder();
    // Components only get the network through `wasi:http` and its
    // allow-list. wasmtime already refuses every socket address by default;
    // turning sockets off here keeps that true whatever its defaults become.
    wasi.allow_tcp(false)
        .allow_udp(false)
        .allow_ip_name_lookup(false);
    if let Some((dir, perms)) = mounted_dir(config)? {
        wasi.preopened_dir(&dir, "/", perms)
            .map_err(|e| Error::msg(format!("dir for {}: opening {dir}: {e}", config.path)))?;
        if let Some(ticket) = &mut ticket {
            ticket.field("dir", dir);
            ticket.field("dir_writable", config.dir_writable);
        }
    }
    let Some(mut ticket) = ticket else {
        bail!("audit capacity exhausted for this turn");
    };
    ticket.field("allowed_hosts", config.allowed_hosts.len());
    ticket.field("max_memory_mb", config.max_memory_mb);
    ticket.field("timeout_secs", config.timeout_secs);

    let mb = memory_cap_mb(config);
    let limits = StoreLimitsBuilder::new().memory_size(mb as usize * 1024 * 1024);

    let state = SandboxState {
        wasi: wasi.build(),
        http_ctx: WasiHttpCtx::new(),
        table: ResourceTable::new(),
        hooks: SandboxHooks {
            audit: audit.clone(),
            ..SandboxHooks::new(config)?
        },
        limits: AuditedLimits {
            limits: limits.build(),
            audit: audit.clone(),
        },
        dir_writable: config.dir_writable,
    };
    let mut store = Store::new(engine, state);
    store.limiter(|s| &mut s.limits);
    // Only a tool call with a `timeout_secs` sets a real deadline.
    Runtime::control_store(&mut store);
    ticket.finish(audit::Decision::Allowed, "ok");
    Ok(store)
}

struct ToolHandle {
    engine: Engine,
    healthy: bool,
    description: ToolDescription,
    config: ComponentConfig,
    audit: SandboxAudit,
    // For making a new instance on every call, if `fresh_per_call` is set.
    pre: tool_guest::ToolGuestPre<SandboxState>,
    instance: tool_guest::ToolGuest,
    store: Store<SandboxState>,
}

impl ToolHandle {
    /// Calls the tool, and says how the call went for its audit record.
    async fn call(&mut self, input: &str) -> (Result<String, String>, &'static str) {
        let fixed;
        let input = if self.config.fixed_input.is_empty() {
            input
        } else {
            match with_fixed_input(input, &self.config.fixed_input) {
                Ok(input) => fixed = input,
                Err(e) => return (Err(e), "invalid_input"),
            }
            &fixed
        };
        let (result, outcome) = self.call_uncapped(input).await;
        (
            result.map(cap_tool_output).map_err(cap_tool_output),
            outcome,
        )
    }

    #[tracing::instrument(name = "component", skip_all, fields(component = ?self.config.path, kind = "tool"))]
    async fn call_uncapped(&mut self, input: &str) -> (Result<String, String>, &'static str) {
        if self.config.fresh_per_call || !self.healthy {
            let mut store = match sandbox_store(&self.engine, &self.config, &self.audit) {
                Ok(store) => store,
                Err(e) => return (Err(e.to_string()), "sandbox_failed"),
            };
            match self.pre.instantiate_async(&mut store).await {
                Ok(instance) => self.instance = instance,
                Err(e) => return (Err(e.to_string()), "trap"),
            }
            self.store = store;
        }

        self.healthy = false;
        // A trap is the guest crashing, as opposed to a tool error it returns.
        let finish = |result: Result<Result<String, String>>| match result {
            Ok(Ok(output)) => (Ok(output), "ok"),
            Ok(Err(error)) => (Err(error), "error"),
            Err(trap) => (Err(trap.to_string()), "trap"),
        };
        let Some(timeout) = self.config.timeout_secs.map(Duration::from_secs) else {
            let result = self
                .instance
                .local_agent_tool_api()
                .call_call(&mut self.store, input)
                .await;
            self.healthy = result.is_ok();
            return finish(result);
        };
        let timed_out = || format!("timed out after {}s", timeout.as_secs());
        // Every store yields at each epoch, even for CPU-bound guest code.
        // Keep that cadence independent of this tool's timeout so shorter
        // run deadlines and cancellation can always be polled by Tokio.
        let call = self
            .instance
            .local_agent_tool_api()
            .call_call(&mut self.store, input);
        match tokio::time::timeout(timeout, call).await {
            Err(_) => (Err(timed_out()), "timeout"),
            Ok(result) => {
                self.healthy = result.is_ok();
                finish(result)
            }
        }
    }
}

/// `schema` without the fields `fixed` sets, so the model isn't asked for
/// them. Fails if the tool has no such field: a misspelled one would
/// otherwise leave the real one up to the model.
fn hide_fixed_input(schema: &str, fixed: &BTreeMap<String, serde_json::Value>) -> Result<String> {
    let mut schema: serde_json::Value = serde_json::from_str(schema)
        .map_err(|e| Error::msg(format!("fixed_input: the tool's input schema: {e}")))?;
    for name in fixed.keys() {
        let known = schema
            .get_mut("properties")
            .and_then(|properties| properties.as_object_mut())
            .and_then(|properties| properties.remove(name));
        if known.is_none() {
            bail!("fixed_input: the tool has no input field '{name}'");
        }
    }
    if let Some(required) = schema.get_mut("required").and_then(|r| r.as_array_mut()) {
        required.retain(|name| !name.as_str().is_some_and(|name| fixed.contains_key(name)));
    }
    Ok(schema.to_string())
}

/// The model's `input` with the fields in `fixed` set, whatever it had there.
fn with_fixed_input(
    input: &str,
    fixed: &BTreeMap<String, serde_json::Value>,
) -> Result<String, String> {
    let mut input: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(input).map_err(|e| format!("input isn't a JSON object: {e}"))?;
    input.extend(fixed.clone());
    Ok(serde_json::Value::Object(input).to_string())
}

async fn load_tool(
    runtime: &Runtime,
    name: &str,
    config: &ComponentConfig,
    cell: &audit::AuditCell,
) -> Result<ToolHandle> {
    let audit = SandboxAudit::new("tool", name, runtime.digest(&config.path), cell);
    let (component, linker, mut store) = load_sandboxed(runtime, config, &audit)?;
    let pre = tool_guest::ToolGuestPre::new(linker.instantiate_pre(&component)?)?;
    let instance = pre.instantiate_async(&mut store).await?;
    let mut description = instance
        .local_agent_tool_api()
        .call_describe(&mut store)
        .await
        .map_err(|e| e.context(format!("describing tool {}", config.path)))?;
    if let Some(note) = dir_note(config) {
        description.description = format!("{} {note}", description.description);
    }
    if !config.fixed_input.is_empty() {
        description.input_schema_json =
            hide_fixed_input(&description.input_schema_json, &config.fixed_input)?;
        let names: Vec<_> = config.fixed_input.keys().map(String::as_str).collect();
        description.description = format!(
            "{} Set by the user's config, not by you: {}.",
            description.description,
            names.join(", ")
        );
    }
    Ok(ToolHandle {
        engine: runtime.engine.clone(),
        healthy: true,
        description,
        config: config.clone(),
        audit,
        pre,
        instance,
        store,
    })
}

/// Creates every writable `dir` before any tool loads, so a read-only tool
/// can share one that didn't exist, whatever order they load in.
fn create_writable_dirs(configs: &BTreeMap<String, ComponentConfig>) -> Result<()> {
    for config in configs.values().filter(|config| config.dir_writable) {
        mounted_dir(config)?;
    }
    Ok(())
}

async fn load_tools(
    runtime: &Runtime,
    configs: &BTreeMap<String, ComponentConfig>,
    cell: &audit::AuditCell,
) -> Result<HashMap<String, ToolHandle>> {
    create_writable_dirs(configs)?;
    let mut tools = HashMap::new();
    for (name, config) in configs {
        let tool = load_tool(runtime, name, config, cell).await?;
        tools.insert(name.clone(), tool);
    }
    Ok(tools)
}

struct ProviderHandle {
    engine: Engine,
    config: ComponentConfig,
    audit: SandboxAudit,
    pre: provider_guest::ProviderGuestPre<SandboxState>,
    healthy: bool,
    model: String,
    instance: provider_guest::ProviderGuest,
    store: Store<SandboxState>,
}

async fn load_provider(
    runtime: &Runtime,
    definition: &AgentDefinition,
    cell: &audit::AuditCell,
) -> Result<ProviderHandle> {
    let config = &definition.provider;
    let audit = SandboxAudit::new(
        "provider",
        &definition.provider_name,
        runtime.digest(&config.component.path),
        cell,
    );
    let (component, linker, mut store) = load_sandboxed(runtime, &config.component, &audit)?;
    let pre = provider_guest::ProviderGuestPre::new(linker.instantiate_pre(&component)?)?;
    let instance = pre.instantiate_async(&mut store).await?;
    Ok(ProviderHandle {
        engine: runtime.engine.clone(),
        config: config.component.clone(),
        audit,
        pre,
        healthy: true,
        model: definition.model().to_string(),
        instance,
        store,
    })
}

/// Whether `id` is fine as a session name: short, and nothing a store using
/// it as a file name or key could misread.
fn validate_session_id(id: &str) -> Result<()> {
    validate_name("session id", id)
}

/// Session ids' rules, for any name a client sends.
fn validate_name(kind: &str, id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!(
            "invalid {kind} '{id}': use up to 64 letters, digits, '-', '_' or '.', \
             not starting with '.'"
        );
    }
    Ok(())
}

/// A session's retained provider and tools, and the turn loop that drives them.
struct SessionComponents {
    provider: ProviderHandle,
    tool_definitions: Vec<ToolDefinition>,
    tools: HashMap<String, ToolHandle>,
    /// Shared with every store above, which record into the running turn's trail.
    audit: audit::AuditCell,
}

fn sort_tool_definitions(definitions: &mut [ToolDefinition]) {
    definitions.sort_unstable_by(|a, b| a.name.cmp(&b.name));
}

/// The system prompt for definitions that don't set `system_prompt`.
const DEFAULT_SYSTEM_PROMPT: &str = "You are a helpful assistant.";
/// `max_tokens` for definitions that don't set one. It's per request, and it
/// covers a reasoning model's hidden reasoning as well as the reply, so it
/// needs headroom. Only tokens actually used are billed.
pub const DEFAULT_MAX_TOKENS: u32 = 16384;

/// `prompt` with the date ahead of it. It goes in the message, not the system
/// prompt, so it's saved with the turn: a session resumed days later shows
/// the model when each turn was, and its earlier messages don't change.
fn dated(prompt: &str, date: chrono::NaiveDate) -> String {
    format!("Today is {}.\n\n{prompt}", date.format("%A, %Y-%m-%d"))
}

impl SessionComponents {
    /// Runs one turn to completion on `history`: calls the model and the
    /// tools it asks for until it finishes, and returns the conversation with
    /// the turn added. An error is why the turn was given up, written for the
    /// user.
    async fn turn(
        &mut self,
        definition: &AgentDefinition,
        mut history: Vec<Message>,
        prompt: String,
        events: &EventSink,
    ) -> Result<Vec<Message>, String> {
        let system = definition
            .system_prompt
            .as_deref()
            .unwrap_or(DEFAULT_SYSTEM_PROMPT);
        let max_tokens = definition.max_tokens;
        // Read every turn, as the host can run for days.
        let prompt = if definition.include_date {
            dated(&prompt, chrono::Local::now().date_naive())
        } else {
            prompt
        };
        history.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text(prompt)],
        });
        for calls in 0.. {
            if definition.max_model_calls.is_some_and(|max| calls >= max) {
                return Err(format!(
                    "stopped after {calls} model {} without a final reply, so this turn \
                     wasn't saved",
                    if calls == 1 { "call" } else { "calls" }
                ));
            }
            let request = ChatRequest {
                system: Some(system.to_string()),
                max_tokens,
                messages: history.clone(),
            };
            let response = self.chat(request, events).await.map_err(|e| describe(&e))?;
            events(serde_json::json!({"kind":"usage",
                "reasoning_tokens":response.reasoning_tokens, "max_tokens":max_tokens,
                "prompt_tokens":response.prompt_tokens,
                "cache_read_tokens":response.cache_read_tokens,
                "cache_creation_tokens":response.cache_creation_tokens}));
            // A cut-off reply may end mid-sentence or mid-tool-call, and keeping
            // it would only confuse the next turn. OpenAI reports "length",
            // Anthropic "max_tokens".
            if matches!(
                response.stop_reason.as_deref(),
                Some("length" | "max_tokens")
            ) {
                return Err(format!(
                    "reply cut off: hit the {max_tokens} token limit, so this turn wasn't saved"
                ));
            }
            let mut tool_results = Vec::new();
            for block in &response.content {
                if let ContentBlock::ToolUse(tool_use) = block {
                    let result = self
                        .call_tool(&tool_use.name, &tool_use.input_json, events)
                        .await;
                    tool_results.push(ContentBlock::ToolResult(ToolResultBlock {
                        tool_use_id: tool_use.id.clone(),
                        content: result.unwrap_or_else(|e| format!("error: {e}")),
                    }));
                }
            }
            history.push(Message {
                role: Role::Assistant,
                content: response.content,
            });
            if tool_results.is_empty() {
                break;
            }
            history.push(Message {
                role: Role::User,
                content: tool_results,
            });
        }
        Ok(history)
    }

    /// One model request, its text emitted as `text` events as it streams in.
    async fn chat(
        &mut self,
        request: ChatRequest,
        events: &EventSink,
    ) -> Result<ChatResponse, ChatError> {
        let (text_tx, mut text_rx) = mpsc::unbounded_channel();
        let tools = self.tool_definitions.clone();
        let reply = run_provider(&mut self.provider, &self.audit, tools, request, text_tx);
        tokio::pin!(reply);
        let response = loop {
            tokio::select! {
                // Text that has arrived goes out before the reply it belongs to.
                biased;
                Some(text) = text_rx.recv() => events(serde_json::json!({"kind":"text", "text":text})),
                response = &mut reply => break response,
            }
        };
        while let Ok(text) = text_rx.try_recv() {
            events(serde_json::json!({"kind":"text", "text":text}));
        }
        response
    }

    async fn call_tool(
        &mut self,
        name: &str,
        input: &str,
        events: &EventSink,
    ) -> Result<String, String> {
        events(serde_json::json!({"kind":"tool_started", "name":name, "input":input}));
        let start = std::time::Instant::now();
        let span = tracing::info_span!("tool", call_id = activity::next_id(),
            tool = ?activity::bounded_name(name),
            component = ?self.tools.get(name).map(|tool| &tool.config.path));
        let guard = activity::Activity::new(span.clone(), "tool");
        let component = match self.tools.get(name) {
            Some(tool) => tool.audit.id.clone(),
            None => Arc::new(audit::ComponentId {
                kind: "unknown",
                name: name.to_string(),
                digest: None,
            }),
        };
        let ticket = self.audit.reserve(&component, "tool.call");
        let result = async {
            let Some(mut ticket) = ticket else {
                return Err("refused: this turn's audit log is full".to_string());
            };
            ticket.field("input_bytes", input.len());
            let (result, decision, outcome) = match self.tools.get_mut(name) {
                Some(tool) => {
                    if !tool.config.fixed_input.is_empty() {
                        // Names only: like the rest of the input, the values
                        // stay out of the record.
                        let names: Vec<_> = tool.config.fixed_input.keys().cloned().collect();
                        ticket.field("fixed_input", names);
                    }
                    let (result, outcome) = tool.call(input).await;
                    (result, audit::Decision::Allowed, outcome)
                }
                None => (
                    Err(format!("no such tool: {name}")),
                    audit::Decision::Denied,
                    "unknown_tool",
                ),
            };
            ticket.field("output_bytes", result.as_ref().map_or(0, String::len));
            ticket.field("elapsed_ms", start.elapsed().as_millis() as u64);
            ticket.finish(decision, outcome);
            result
        }
        .instrument(span)
        .await;
        guard.finish(
            if result.is_ok() { "ok" } else { "error" },
            result.as_ref().map_or(0, String::len),
            None,
        );
        // For whoever is watching, not the model: a tool can fail to mention
        // that it was denied something, and its result is all the model gets.
        let denials = self.audit.take_denials();
        // The error is what the model sees as the tool result, so it is no more private than the session.
        events(
            serde_json::json!({"kind":"tool_finished", "name":name, "ok":result.is_ok(),
            "elapsed_ms":start.elapsed().as_millis() as u64,
            "bytes":result.as_ref().map_or(0, String::len), "error":result.as_ref().err(),
            "denied":denials.count, "denials":denials.what}),
        );
        result
    }
}

/// A model error as the user sees it.
fn describe(error: &ChatError) -> String {
    match error {
        ChatError::InvalidRequest(m) => format!("invalid request: {m}"),
        ChatError::Network(m) => format!("network error: {m}"),
        ChatError::Api(detail) => format!(
            "API error {}: {}",
            detail.status,
            api_error_message(&detail.body).unwrap_or_else(|| detail.body.trim().to_string())
        ),
        ChatError::Internal(m) => format!("internal error: {m}"),
    }
}

/// The message out of an API error body shaped like
/// `{"error": {"message": ...}}`, which both Anthropic and OpenAI use.
fn api_error_message(body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    Some(body["error"]["message"].as_str()?.to_string())
}

/// Calls the provider's `chat` and forwards its reply: text pieces into
/// `text_tx` as they arrive, then the whole response as the return value.
#[tracing::instrument(name = "provider", skip_all, fields(component = tracing::field::Empty))]
async fn run_provider(
    provider: &mut ProviderHandle,
    audit: &audit::AuditCell,
    tools: Vec<ToolDefinition>,
    request: ChatRequest,
    text_tx: mpsc::UnboundedSender<String>,
) -> Result<ChatResponse, ChatError> {
    tracing::Span::current().record("component", tracing::field::debug(&provider.config.path));
    let Some(mut ticket) = audit.reserve(&provider.audit.id, "provider.chat") else {
        return Err(ChatError::Internal(
            "refused: this turn's audit log is full".to_string(),
        ));
    };
    ticket.field("model", provider.model.as_str());
    ticket.field("tools", tools.len());
    if !provider.healthy {
        let mut store = sandbox_store(&provider.engine, &provider.config, &provider.audit)
            .map_err(|e| ChatError::Internal(e.to_string()))?;
        let instance = provider
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| ChatError::Internal(e.to_string()))?;
        provider.store = store;
        provider.instance = instance;
    }
    let guard = activity::Activity::new(tracing::Span::current(), "provider");
    provider.healthy = false;
    let ProviderHandle {
        model,
        instance,
        store,
        healthy,
        ..
    } = &mut *provider;
    let (response_tx, response_rx) = oneshot::channel();

    let outcome = store
        .run_concurrent(async |accessor| -> Result<_> {
            let ChatStream { text, response } = instance
                .local_agent_provider_api()
                .call_chat(accessor, model.clone(), tools, request)
                .await?;
            accessor.with(|mut store| -> Result<()> {
                text.pipe(&mut store, ChannelConsumer(text_tx))?;
                response.pipe(&mut store, OneshotConsumer(Some(response_tx)))
            })?;
            // Keeps the provider's store running until its reply is done.
            Ok(response_rx.await)
        })
        .await;

    let (result, audited) = match outcome {
        Ok(Ok(Ok(response))) => {
            *healthy = true;
            let audited = if response.is_ok() { "ok" } else { "error" };
            (response, audited)
        }
        Ok(Ok(Err(_))) => (
            Err(ChatError::Internal(
                "provider dropped its response".to_string(),
            )),
            "dropped_response",
        ),
        Ok(Err(trap)) | Err(trap) => (
            Err(ChatError::Internal(format!("provider trapped: {trap:?}"))),
            "trap",
        ),
    };
    guard.finish(if result.is_ok() { "ok" } else { "error" }, 0, None);
    ticket.finish(audit::Decision::Allowed, audited);
    result
}

/// Drains a stream a guest returned into a channel.
struct ChannelConsumer<T>(mpsc::UnboundedSender<T>);

impl<T: Lift + Send + Sync + 'static, D> StreamConsumer<D> for ChannelConsumer<T> {
    type Item = T;

    fn poll_consume(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, T>,
        _: bool,
    ) -> Poll<Result<StreamResult>> {
        // `read` only fills up to the buffer's capacity.
        let mut items = Vec::with_capacity(source.remaining(&mut store));
        source.read(&mut store, &mut items)?;
        for item in items {
            if self.0.send(item).is_err() {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

/// Hands the value of a future a guest returned to a oneshot channel.
struct OneshotConsumer<T>(Option<oneshot::Sender<T>>);

impl<T: Lift + Send + Sync + 'static, D> FutureConsumer<D> for OneshotConsumer<T> {
    type Item = T;

    fn poll_consume(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<D>,
        mut source: Source<'_, T>,
        _: bool,
    ) -> Poll<Result<()>> {
        let mut value = None;
        source.read(&mut store, &mut value)?;
        if let (Some(value), Some(tx)) = (value, self.get_mut().0.take()) {
            let _ = tx.send(value);
        }
        Poll::Ready(Ok(()))
    }
}

/// Native service runtime. Compiled code is shared globally; component stores
/// are retained per session and serialized across turns, including runtime clones.
#[derive(Clone)]
pub struct Runtime {
    engine: Engine,
    config: Arc<ZaunConfig>,
    agents: Arc<BTreeMap<String, AgentDefinition>>,
    components: Arc<HashMap<String, Component>>,
    /// Every configured provider, then every tool, each sorted by name.
    capabilities: Arc<Vec<inspect::Capabilities>>,
    /// Each component file's SHA-256, as read when it was loaded, for audit records.
    digests: Arc<HashMap<String, String>>,
    /// Each agent definition's version, by agent name.
    versions: Arc<BTreeMap<String, version::AgentVersion>>,
    _ticker: Arc<EpochTicker>,
    sessions: Arc<std::sync::Mutex<HashMap<String, SessionSlot>>>,
}

/// A session's retained components, and the agent definition they were built for.
type SessionSlot = Arc<Mutex<Option<(String, SessionComponents)>>>;

struct EpochTicker(Arc<AtomicBool>);

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub type EventSink = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

impl Runtime {
    /// Loads every component and resolves named tools directly from the
    /// config.
    pub async fn new(path: &str) -> Result<Self> {
        Self::from_config(load_config(path)?).await
    }

    async fn from_config(config: ZaunConfig) -> Result<Self> {
        let agents = resolve_agents(&config)?;
        for (entry, component) in config_entries(&config) {
            SandboxHooks::new(component).map_err(|e| Error::msg(format!("{entry}: {e}")))?;
        }
        for (name, provider) in &config.providers {
            if !provider.component.fixed_input.is_empty() {
                bail!("[providers.{name}]: fixed_input is only for tools");
            }
        }
        let engine = new_engine()?;
        let mut components = HashMap::new();
        let mut digests = HashMap::new();
        for path in sandboxed_components(&config).map(|component| &component.path) {
            if components.contains_key(path) {
                continue;
            }
            let context = |e: &dyn std::fmt::Display| format!("loading component {path}: {e}");
            // Compiled from the same bytes that are hashed, so the digest
            // names exactly the code that runs.
            let bytes = std::fs::read(path).map_err(|e| Error::msg(context(&e)))?;
            let digest = audit::digest(&bytes);
            // Before compiling, so bytes that don't match a pin never run.
            for component in sandboxed_components(&config).filter(|c| &c.path == path) {
                check_sha256(component, &digest)?;
            }
            let component = Component::new(&engine, &bytes)
                .map_err(|e| e.context(format!("loading component {path}")))?;
            components.insert(path.clone(), component);
            digests.insert(path.clone(), digest);
        }
        let capabilities: Vec<_> = config
            .providers
            .iter()
            .map(|(name, provider)| (inspect::ComponentKind::Provider, name, &provider.component))
            .chain(
                config
                    .tools
                    .iter()
                    .map(|(name, tool)| (inspect::ComponentKind::Tool, name, tool)),
            )
            .map(|(kind, name, component)| {
                inspect::Capabilities::new(
                    &engine,
                    &components[&component.path],
                    kind,
                    name,
                    component,
                )
            })
            .collect();
        let mut versions = agent_versions(&agents, &capabilities, &digests);
        for (name, version) in &mut versions {
            version.sources = agent_sources(&config, &agents[name]);
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let ticker = engine.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(EPOCH_TICK);
                ticker.increment_epoch();
            }
        });
        let runtime = Self {
            engine,
            config: Arc::new(config),
            agents: Arc::new(agents),
            components: Arc::new(components),
            capabilities: Arc::new(capabilities),
            digests: Arc::new(digests),
            versions: Arc::new(versions),
            _ticker: Arc::new(EpochTicker(stopped)),
            sessions: Arc::new(std::sync::Mutex::new(HashMap::new())),
        };
        // Only the tool knows its fields, so ask it now rather than let a
        // misspelled one fail every run. It needs no files to answer.
        for (name, tool) in &runtime.config.tools {
            if !tool.fixed_input.is_empty() {
                let config = ComponentConfig {
                    dir: None,
                    dir_writable: false,
                    ..tool.clone()
                };
                load_tool(&runtime, name, &config, &Default::default())
                    .await
                    .map_err(|e| Error::msg(format!("[tools.{name}]: {e}")))?;
            }
        }
        Ok(runtime)
    }

    /// The agent definitions runs can use, sorted by name.
    pub fn agents(&self) -> Vec<AgentInfo> {
        self.agents
            .iter()
            .map(|(name, definition)| AgentInfo {
                name: name.clone(),
                provider: definition.provider_name.clone(),
                model: definition.model().to_string(),
                tools: definition.tools.keys().cloned().collect(),
                max_tokens: definition.max_tokens,
                max_model_calls: definition.max_model_calls,
                version: self.versions[name].id.clone(),
                tool_access: self
                    .capabilities
                    .iter()
                    .filter(|caps| {
                        caps.kind == inspect::ComponentKind::Tool
                            && definition.tools.contains_key(&caps.name)
                    })
                    .map(|caps| (caps.name.clone(), caps.summary()))
                    .collect(),
            })
            .collect()
    }

    /// What every configured provider and tool can do, providers first.
    pub fn capabilities(&self) -> Vec<inspect::Capabilities> {
        self.capabilities.to_vec()
    }

    /// The version of the definition runs of `agent` get.
    pub fn agent_version(&self, agent: &str) -> Option<version::AgentVersion> {
        self.versions.get(agent).cloned()
    }

    /// Every agent definition's version, by agent name.
    pub fn agent_versions(&self) -> BTreeMap<String, version::AgentVersion> {
        self.versions.as_ref().clone()
    }

    /// What runs of `agent` would use now; see `version::pin`.
    pub fn pin(&self, agent: &str) -> Option<version::Pin> {
        version::pin(&self.agents(), agent)
    }

    fn digest(&self, path: &str) -> Option<String> {
        self.digests.get(path).cloned()
    }

    /// Refuses a config that mounts `protected` (the service's data
    /// directory, with its API token and database) into any component, or
    /// mounts a directory inside it.
    pub fn check_dirs_exclude(&self, protected: &std::path::Path) -> Result<()> {
        dirs_exclude(&self.config, protected)
    }

    fn component(&self, path: &str) -> Result<Component> {
        self.components
            .get(path)
            .cloned()
            .ok_or_else(|| Error::msg(format!("component {path} not preloaded")))
    }

    /// Yielding at each epoch lets Tokio poll timeouts and drop a cancelled
    /// run's future even while guest code is CPU-bound.
    fn control_store<T: Send + 'static>(store: &mut Store<T>) {
        store.epoch_deadline_callback(|_| Ok(wasmtime::UpdateDeadline::Yield(1)));
        store.set_epoch_deadline(1);
    }

    /// Runs one turn of `session_id` with `agent`, continuing the
    /// conversation in `transcript` (from an earlier turn's return value;
    /// `None` for a new session). Returns the transcript with this turn
    /// added, for the caller to keep: nothing is saved here, so a turn that
    /// fails, is cancelled or never returns leaves the conversation as it was.
    #[tracing::instrument(name = "turn", skip_all, fields(agent = ?agent, session = ?session_id))]
    pub async fn run_turn(
        &self,
        agent: &str,
        session_id: &str,
        transcript: Option<&str>,
        prompt: &str,
        events: EventSink,
    ) -> Result<String> {
        validate_session_id(session_id)?;
        let definition = self
            .agents
            .get(agent)
            .ok_or_else(|| Error::msg(format!("unknown agent '{agent}'")))?;
        let history = match transcript {
            None => Vec::new(),
            Some(text) => transcript::decode(text).map_err(|error| {
                tracing::warn!(%error, "could not decode transcript");
                Error::new(TurnFailed(
                    "could not load this session's history".to_string(),
                ))
            })?,
        };
        let session = self
            .sessions
            .lock()
            .unwrap()
            .entry(session_id.to_owned())
            .or_default()
            .clone();
        let mut cached = session.lock().await;
        // Taking the components out makes cancellation/panics discard interrupted
        // stores automatically. A normally returned turn puts them back, even if
        // the agent reports an application error (e.g. a rejected API request).
        // A turn with a different definition starts over with that definition's
        // own instances; it never inherits another agent's provider or tool state.
        let reused = match cached.take() {
            Some((cached_agent, components)) if cached_agent == agent => Some(components),
            _ => None,
        };
        let cell = reused
            .as_ref()
            .map_or_else(audit::AuditCell::default, |components| {
                components.audit.clone()
            });
        // What this run is allowed, ahead of its trail, which names it. The
        // service stores each version once and links the run to it.
        let version = &self.versions[agent];
        events(serde_json::json!({"kind":"agent_version", "id":version.id,
            "agent":agent, "definition":version.definition}));
        // Started before loading, so a new session's sandboxes are recorded too.
        let trail = cell.begin(agent, session_id, &version.id, events.clone());
        let mut components = match reused {
            Some(components) => components,
            None => match self.load_session(definition, cell).await {
                Ok(components) => components,
                Err(error) => {
                    trail.finish("failed");
                    return Err(error);
                }
            },
        };
        let result = components
            .turn(definition, history, prompt.to_string(), &events)
            .await;
        *cached = Some((agent.to_string(), components));
        trail.finish(if result.is_ok() {
            "completed"
        } else {
            "failed"
        });
        result
            .map(|history| transcript::encode(&history))
            .map_err(|message| Error::new(TurnFailed(redact(&self.config, &message))))
    }

    async fn load_session(
        &self,
        definition: &AgentDefinition,
        audit: audit::AuditCell,
    ) -> Result<SessionComponents> {
        let provider = load_provider(self, definition, &audit).await?;
        let tools = load_tools(self, &definition.tools, &audit).await?;
        let mut definitions: Vec<_> = tools
            .iter()
            .map(|(name, tool)| ToolDefinition {
                name: name.clone(),
                description: tool.description.description.clone(),
                input_schema_json: tool.description.input_schema_json.clone(),
            })
            .collect();
        sort_tool_definitions(&mut definitions);
        Ok(SessionComponents {
            provider,
            tools,
            tool_definitions: definitions,
            audit,
        })
    }
}

/// The releases `agent`'s components were installed from. Only for files the
/// config pins: another file at the same path isn't that release.
fn agent_sources(config: &ZaunConfig, agent: &AgentDefinition) -> version::Sources {
    let provider = config.providers.get(&agent.provider_name);
    provider
        .map(|p| (format!("providers.{}", agent.provider_name), &p.component))
        .into_iter()
        .chain(agent.tools.iter().map(|(n, t)| (format!("tools.{n}"), t)))
        .filter(|(_, component)| component.sha256.is_some())
        .filter_map(|(table, component)| Some((table, component.source.clone()?)))
        .collect()
}

/// Each agent definition's version, from the capabilities and digests of
/// the components it uses.
fn agent_versions(
    agents: &BTreeMap<String, AgentDefinition>,
    capabilities: &[inspect::Capabilities],
    digests: &HashMap<String, String>,
) -> BTreeMap<String, version::AgentVersion> {
    let component = |kind, name: &str| {
        let capabilities = capabilities
            .iter()
            .find(|caps| caps.kind == kind && caps.name == name)
            .expect("every configured component has capabilities");
        version::ComponentSnapshot {
            digest: digests.get(&capabilities.path).map(String::as_str),
            capabilities,
        }
    };
    agents
        .iter()
        .map(|(name, definition)| {
            let prompt = definition
                .system_prompt
                .as_deref()
                .unwrap_or(DEFAULT_SYSTEM_PROMPT);
            let snapshot = version::Snapshot {
                schema: version::SCHEMA_VERSION,
                agent: name,
                model: definition.model(),
                provider: component(inspect::ComponentKind::Provider, &definition.provider_name),
                tools: definition
                    .tools
                    .keys()
                    .map(|tool| component(inspect::ComponentKind::Tool, tool))
                    .collect(),
                host_tools: [],
                delegates: [],
                max_tokens: definition.max_tokens,
                max_model_calls: definition.max_model_calls,
                system_prompt_sha256: audit::digest(prompt.as_bytes()),
                include_date: definition.include_date,
            };
            (name.clone(), snapshot.version())
        })
        .collect()
}

/// The engine every component runs on.
fn new_engine() -> Result<Engine> {
    let mut options = Config::new();
    options
        .wasm_component_model(true)
        .wasm_component_model_async(true)
        .epoch_interruption(true);
    options.cache(Some(Cache::from_file(None)?));
    Engine::new(&options)
}

/// Fails if `component` pins a digest that `actual` doesn't match.
fn check_sha256(component: &ComponentConfig, actual: &str) -> Result<()> {
    let Some(expected) = &component.sha256 else {
        return Ok(());
    };
    let expected = install::normalize_digest(expected)
        .map_err(|e| Error::msg(format!("sha256 for component {}: {e}", component.path)))?;
    if expected != actual {
        bail!(
            "component {} is {actual}, but its config pins sha256 = \"{expected}\"; \
             the file changed since it was installed",
            component.path
        );
    }
    Ok(())
}

/// Every sandboxed component `config` declares: providers and tools.
fn sandboxed_components(config: &ZaunConfig) -> impl Iterator<Item = &ComponentConfig> {
    config_entries(config).map(|(_, component)| component)
}

/// `sandboxed_components`, each with the table that declares it, e.g.
/// `[tools.search]`. Errors in the config name that rather than the
/// component's file, which several tables can share.
fn config_entries(config: &ZaunConfig) -> impl Iterator<Item = (String, &ComponentConfig)> {
    config
        .providers
        .iter()
        .map(|(name, provider)| (format!("[providers.{name}]"), &provider.component))
        .chain(
            config
                .tools
                .iter()
                .map(|(name, tool)| (format!("[tools.{name}]"), tool)),
        )
}

fn dirs_exclude(config: &ZaunConfig, protected: &std::path::Path) -> Result<()> {
    let Ok(protected) = protected.canonicalize() else {
        return Ok(());
    };
    for (entry, component) in config_entries(config) {
        let Some(dir) = &component.dir else { continue };
        // A dir that doesn't exist yet can't contain anything.
        let Ok(dir) = std::path::Path::new(dir).canonicalize() else {
            continue;
        };
        if protected.starts_with(&dir) || dir.starts_with(&protected) {
            bail!(
                "{entry}: dir {} would give it zaun's data directory {}; \
                 use a dedicated directory",
                dir.display(),
                protected.display()
            );
        }
    }
    Ok(())
}

/// Strips configured credentials out of a message headed for run storage
/// and the user, in case a server reflected one back in an error.
fn redact(config: &ZaunConfig, message: &str) -> String {
    let mut secrets: Vec<&str> = sandboxed_components(config)
        .flat_map(|component| component.headers.values())
        // The whole value, and its parts, e.g. the token in "Bearer <token>".
        .flat_map(|header| {
            std::iter::once(header.value.as_str()).chain(header.value.split_whitespace())
        })
        .filter(|secret| secret.len() >= 8)
        .collect();
    // Longest first, so a value is redacted whole before any part of it.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut message = message.to_string();
    for secret in secrets {
        message = message.replace(secret, "[redacted]");
    }
    if message.chars().count() > MAX_ERROR_CHARS {
        message = message
            .chars()
            .take(MAX_ERROR_CHARS - 1)
            .collect::<String>()
            + "…";
    }
    message
}

/// Longest turn error kept; API error bodies can be whole HTML pages.
const MAX_ERROR_CHARS: usize = 500;

/// A turn the agent gave up on, with a message written for the user (e.g.
/// "API error 401: invalid x-api-key"). Credentials are already redacted.
/// Any other `run_turn` error is internal and may contain secrets.
#[derive(Debug)]
pub struct TurnFailed(pub String);

impl std::fmt::Display for TurnFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TurnFailed {}

pub fn check_session_id(id: &str) -> Result<()> {
    validate_session_id(id)
}

/// Schedule ids follow session ids' rules.
pub fn check_schedule_id(id: &str) -> Result<()> {
    validate_name("schedule id", id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks(toml: &str) -> Result<SandboxHooks> {
        let config: ComponentConfig = toml::from_str(toml).unwrap();
        SandboxHooks::new(&config)
    }

    /// Held by the tests that send requests through `SandboxHooks`. Run at
    /// the same time, the one without a log subscriber can register
    /// `send_request`'s span and events while the other's subscriber is
    /// being installed, and tracing then caches them as disabled, so the
    /// logging test sees them missing.
    static OUTBOUND_HTTP_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn outbound_http_logs_policy_headers_errors_and_interruption_without_payloads() {
        use http_body_util::BodyExt;
        use std::io::{Read, Write};
        let capture = activity::tests::Capture::default();
        let _serial = OUTBOUND_HTTP_TESTS.lock().await;
        let _subscriber = tracing::subscriber::set_default(capture.subscriber());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut bytes = [0; 4096];
            let count = socket.read(&mut bytes).unwrap();
            assert!(count > 0);
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let mut hooks = hooks(
            r#"path = "test-component.wasm"
            allowed_hosts = ["127.0.0.1"]"#,
        )
        .unwrap();
        let request = |url: String| {
            http::Request::get(url)
                .header("authorization", "HEADER_SECRET")
                .body(
                    http_body_util::Empty::new()
                        .map_err(|never| match never {})
                        .boxed_unsync(),
                )
                .unwrap()
        };
        let call = |hooks: &mut SandboxHooks, url| {
            hooks.send_request(request(url), None, Box::new(async { Ok(()) }))
        };
        let (response, io) = Box::into_pin(call(
            &mut hooks,
            format!("http://127.0.0.1:{port}/PATH_SECRET?QUERY_SECRET"),
        ))
        .await
        .unwrap();
        assert_eq!(response.status(), 204);
        drop(io);
        server.join().unwrap();
        assert!(
            Box::into_pin(call(
                &mut hooks,
                "http://denied.invalid/PATH_SECRET?QUERY_SECRET".into()
            ))
            .await
            .is_err()
        );
        // A reserved then closed local port gives a deterministic transport failure.
        assert!(
            Box::into_pin(call(
                &mut hooks,
                format!("http://127.0.0.1:{port}/ERROR_SECRET")
            ))
            .await
            .is_err()
        );
        // Even a request dropped before its first poll records interruption.
        drop(call(
            &mut hooks,
            format!("http://127.0.0.1:{port}/DROP_SECRET"),
        ));
        let logs = capture.text();
        for expected in [
            "allowed=true",
            "allowed=false",
            "headers_received",
            "denied",
            "transport_error",
            "interrupted",
            "status=204",
            "test-component.wasm",
        ] {
            assert!(logs.contains(expected), "{expected}: {logs}");
        }
        for secret in [
            "PATH_SECRET",
            "QUERY_SECRET",
            "HEADER_SECRET",
            "ERROR_SECRET",
            "DROP_SECRET",
        ] {
            assert!(!logs.contains(secret), "{logs}");
        }
    }

    #[tokio::test]
    async fn outbound_http_is_audited_without_payloads_and_refused_once_the_log_is_full() {
        let _serial = OUTBOUND_HTTP_TESTS.lock().await;
        use http_body_util::BodyExt;
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut bytes = [0; 4096];
            assert!(socket.read(&mut bytes).unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let records = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink_records = records.clone();
        let cell = audit::AuditCell::default();
        let turn = cell.begin(
            "default",
            "s1",
            "sha256:00",
            Arc::new(move |value| sink_records.lock().unwrap().push(value)),
        );
        let mut hooks = SandboxHooks {
            audit: SandboxAudit::new("tool", "fetch", Some("sha256:00".into()), &cell),
            ..hooks(
                r#"path = "test-component.wasm"
                allowed_hosts = ["127.0.0.1"]
                headers = { authorization = { value = "CONFIG_SECRET_VALUE", hosts = ["127.0.0.1"] } }"#,
            )
            .unwrap()
        };
        let call = |hooks: &mut SandboxHooks, url: String| {
            let request = http::Request::get(url)
                .body(
                    http_body_util::Empty::new()
                        .map_err(|never| match never {})
                        .boxed_unsync(),
                )
                .unwrap();
            Box::into_pin(hooks.send_request(request, None, Box::new(async { Ok(()) })))
        };
        let (response, io) = call(&mut hooks, format!("http://127.0.0.1:{port}/PATH_SECRET"))
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
        drop(io);
        server.join().unwrap();
        assert!(
            call(&mut hooks, "http://denied.invalid/QUERY?SECRET".into())
                .await
                .is_err()
        );
        // The listener is gone, so this fails in transport.
        assert!(
            call(&mut hooks, format!("http://127.0.0.1:{port}/"))
                .await
                .is_err()
        );
        drop(call(
            &mut hooks,
            format!("http://127.0.0.1:{port}/DROP_SECRET"),
        ));
        // A denied request whose future the guest drops unpolled is still
        // a denial.
        drop(call(&mut hooks, "http://denied.invalid/DROPPED".into()));

        let text = serde_json::to_string(&*records.lock().unwrap()).unwrap();
        for secret in ["CONFIG_SECRET_VALUE", "PATH_SECRET", "QUERY", "DROP_SECRET"] {
            assert!(!text.contains(secret), "{text}");
        }
        {
            let records = records.lock().unwrap();
            let http: Vec<_> = records
                .iter()
                .filter(|r| r["action"] == "http.request")
                .collect();
            let outcomes: Vec<_> = http
                .iter()
                .map(|r| {
                    (
                        r["decision"].as_str().unwrap(),
                        r["outcome"].as_str().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                outcomes,
                [
                    ("allowed", "response"),
                    ("denied", "not_allowed_host"),
                    ("allowed", "transport_error"),
                    ("allowed", "interrupted"),
                    ("denied", "not_allowed_host"),
                ]
            );
            assert_eq!(http[0]["status"], 204);
            assert_eq!(http[0]["host"], "127.0.0.1");
            assert_eq!(http[0]["component"]["name"], "fetch");
            // Plain HTTP: the credential is held back, and only counted.
            assert_eq!(http[0]["credentials_added"], 0);
            assert_eq!(http[0]["credentials_withheld"], 1);
            assert_eq!(http[1]["host"], "denied.invalid");
        }

        // Filling the log, even with denied requests, refuses everything
        // after, allowed hosts included, rather than letting it go unrecorded.
        for _ in 5..audit::MAX_EVENTS_PER_TURN {
            assert!(
                call(&mut hooks, "http://denied.invalid/".into())
                    .await
                    .is_err()
            );
        }
        assert!(
            call(&mut hooks, format!("http://127.0.0.1:{port}/"))
                .await
                .is_err()
        );
        turn.finish("failed");
        let records = records.lock().unwrap();
        let last = records.last().unwrap();
        assert_eq!(last["action"], "turn.finished");
        assert_eq!(last["refused"], 1);
        assert_eq!(last["records"].as_u64().unwrap() as usize, records.len());
        assert!(
            records
                .iter()
                .any(|r| r["action"] == "audit.capacity_exhausted")
        );
    }

    /// The headers `hooks` would add to a GET of `url`.
    fn sent(hooks: &SandboxHooks, url: &str) -> Vec<(String, String)> {
        let mut request = http::Request::get(url).body(()).unwrap();
        let host = request.uri().host().unwrap().to_lowercase();
        hooks.add_headers(&mut request, &host);
        request
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string()))
            .collect()
    }

    #[test]
    fn turn_errors_redact_configured_credentials() {
        let config: ZaunConfig = toml::from_str(
            r#"
            [providers.main]
            path = "provider.wasm"
            model = "m"
            allowed_hosts = ["api.example.com"]
            headers = { authorization = { value = "Bearer sk-live-12345", hosts = ["api.example.com"] } }
            [tools.tool]
            path = "tool.wasm"
            allowed_hosts = ["tool.example.com"]
            headers = { x-key = { value = "tool-key-abcdef", hosts = ["tool.example.com"] }, x-client = { value = "zaun", hosts = ["tool.example.com"] } }
            "#,
        )
        .unwrap();
        assert_eq!(
            redact(&config, "API error 401: bad header 'Bearer sk-live-12345'"),
            "API error 401: bad header '[redacted]'"
        );
        assert_eq!(
            redact(&config, "token sk-live-12345 and tool-key-abcdef rejected"),
            "token [redacted] and [redacted] rejected"
        );
        // Short values like "zaun" would mangle ordinary words.
        assert_eq!(redact(&config, "zaun failed"), "zaun failed");
        let long = redact(&config, &"x".repeat(2000));
        assert_eq!(long.chars().count(), MAX_ERROR_CHARS);
        assert!(long.ends_with('…'));
    }

    const CONFIG: &str = r#"
        path = "tool.wasm"
        allowed_hosts = ["api.example.com", "CDN.example.com"]
        headers = { authorization = { value = "Bearer secret", hosts = ["api.example.com"] }, x-client = { value = "zaun", hosts = ["api.example.com", "cdn.example.com"] } }
    "#;

    #[test]
    fn header_only_goes_to_its_hosts() {
        let hooks = hooks(CONFIG).unwrap();
        assert_eq!(
            sent(&hooks, "https://api.example.com/search"),
            [
                ("authorization".to_string(), "Bearer secret".to_string()),
                ("x-client".to_string(), "zaun".to_string()),
            ]
        );
        assert_eq!(
            sent(&hooks, "https://cdn.example.com/x"),
            [("x-client".to_string(), "zaun".to_string())]
        );
    }

    #[test]
    fn no_headers_over_plain_http() {
        let hooks = hooks(CONFIG).unwrap();
        assert!(sent(&hooks, "http://api.example.com/search").is_empty());
    }

    const GATEWAY: &str = r#"
        path = "provider.wasm"
        allowed_hosts = ["api.example.com"]
        base_url = "http://gateway.internal:8080/v1/example/conn/"
    "#;

    /// Where `hooks` would send a GET of `url`, and its Host header.
    fn redirected(hooks: &SandboxHooks, url: &str) -> Result<(String, String)> {
        let mut request = http::Request::get(url)
            .header("host", "api.example.com")
            .body(())
            .unwrap();
        hooks.base_url.as_ref().unwrap().redirect(&mut request)?;
        let host = request.headers()["host"].to_str().unwrap().to_string();
        assert_eq!(request.headers().get_all("host").iter().count(), 1);
        Ok((request.uri().to_string(), host))
    }

    #[test]
    fn base_url_keeps_the_path_and_query() {
        let hooks = hooks(GATEWAY).unwrap();
        for (url, expected) in [
            ("https://api.example.com/v1/messages", "/v1/messages"),
            ("https://api.example.com/a?b=../c", "/a?b=../c"),
            ("https://api.example.com", "/"),
            ("https://api.example.com?q=1", "/?q=1"),
            ("https://api.example.com/a..b/...", "/a..b/..."),
        ] {
            assert_eq!(
                redirected(&hooks, url).unwrap(),
                (
                    format!("http://gateway.internal:8080/v1/example/conn{expected}"),
                    "gateway.internal:8080".to_string()
                ),
                "{url}"
            );
        }
    }

    #[test]
    fn requests_cannot_climb_out_of_base_url() {
        let hooks = hooks(GATEWAY).unwrap();
        for path in [
            "/../other",
            "/v1/../../other",
            "/v1/..",
            "/./v1",
            "/%2e%2E/other",
            "/.%2e/other",
            "/x%2f..%2Fother",
            "/x%5c..%5Cother",
            "/%252e%252e/other",
            "/%25252e./other",
        ] {
            let url = format!("https://api.example.com{path}");
            assert!(redirected(&hooks, &url).is_err(), "{path}");
        }
    }

    #[test]
    fn base_url_must_be_usable() {
        let error = |hosts: &str, rest: &str| {
            hooks(&format!(
                "path = \"p.wasm\"\nallowed_hosts = {hosts}\n{rest}"
            ))
            .err()
            .unwrap()
            .to_string()
        };
        let one = r#"["api.example.com"]"#;
        for (url, expected) in [
            ("/v1", "must start with"),
            ("gateway.internal", "must start with"),
            ("ftp://gateway.internal", "must be http or https"),
            ("http://gateway.internal/?a=b", "query or fragment"),
            ("http://gateway.internal/#a", "query or fragment"),
            ("http://gateway.internal/a/../b", "'.' or '..'"),
        ] {
            let error = error(one, &format!("base_url = {url:?}"));
            assert!(error.contains(expected), "{url}: {error}");
        }
        let secret = error(one, r#"base_url = "http://user:SECRET@gateway.internal""#);
        assert!(secret.contains("username or password"), "{secret}");
        assert!(!secret.contains("SECRET"), "{secret}");
        for hosts in ["[]", r#"["a.example", "b.example"]"#] {
            let error = error(hosts, r#"base_url = "https://gateway.internal""#);
            assert!(error.contains("exactly one host"), "{error}");
        }
    }

    #[test]
    fn base_url_never_redirects_a_header_by_itself() {
        let config = |base: &str, host: &str| {
            hooks(&format!(
                r#"
                path = "provider.wasm"
                allowed_hosts = ["api.example.com"]
                base_url = "{base}"
                headers = {{ x-api-key = {{ value = "k", hosts = ["{host}"] }} }}
                "#
            ))
        };
        let error = config("https://gateway.example", "api.example.com")
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("is not base_url's host"), "{error}");
        let error = config("http://gateway.example", "gateway.example")
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("never sent to a plain http"), "{error}");
        let hooks = config("https://gateway.example", "Gateway.example").unwrap();
        assert_eq!(
            sent(&hooks, "https://gateway.example/v1"),
            [("x-api-key".to_string(), "k".to_string())]
        );
    }

    #[tokio::test]
    async fn base_url_requests_reach_the_gateway_and_are_audited() {
        let _serial = OUTBOUND_HTTP_TESTS.lock().await;
        use http_body_util::BodyExt;
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut bytes = [0; 4096];
            let count = socket.read(&mut bytes).unwrap();
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .unwrap();
            String::from_utf8_lossy(&bytes[..count]).to_lowercase()
        });
        let records = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let sink_records = records.clone();
        let cell = audit::AuditCell::default();
        let turn = cell.begin(
            "default",
            "s1",
            "sha256:00",
            Arc::new(move |value| sink_records.lock().unwrap().push(value)),
        );
        let mut hooks = SandboxHooks {
            audit: SandboxAudit::new("provider", "main", None, &cell),
            ..hooks(&format!(
                "path = \"p.wasm\"\nallowed_hosts = [\"api.example.com\"]\n\
                 base_url = \"http://127.0.0.1:{port}/PATH_SECRET\""
            ))
            .unwrap()
        };
        let call = |hooks: &mut SandboxHooks, url: &str| {
            let request = http::Request::get(url)
                .header("host", "api.example.com")
                .body(
                    http_body_util::Empty::new()
                        .map_err(|never| match never {})
                        .boxed_unsync(),
                )
                .unwrap();
            Box::into_pin(hooks.send_request(request, None, Box::new(async { Ok(()) })))
        };
        let (response, io) = call(&mut hooks, "https://api.example.com/v1/messages")
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
        drop(io);
        let request = server.join().unwrap();
        assert!(
            request.starts_with("get /path_secret/v1/messages http/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.contains(&format!("host: 127.0.0.1:{port}\r\n")),
            "{request}"
        );
        // The gateway's own host isn't on the allow-list, so naming it
        // directly doesn't get around `base_url`'s path.
        for url in [
            "https://api.example.com/../other".to_string(),
            format!("http://127.0.0.1:{port}/other"),
        ] {
            assert!(call(&mut hooks, &url).await.is_err(), "{url}");
        }
        turn.finish("completed");

        let records = records.lock().unwrap();
        assert!(
            !serde_json::to_string(&*records)
                .unwrap()
                .contains("PATH_SECRET")
        );
        let http: Vec<_> = records
            .iter()
            .filter(|r| r["action"] == "http.request")
            .collect();
        assert_eq!(http.len(), 3);
        assert_eq!(http[0]["host"], "api.example.com");
        assert_eq!(http[0]["sent_to"], format!("http://127.0.0.1:{port}"));
        assert_eq!(http[0]["outcome"], "response");
        assert_eq!(http[1]["decision"], "denied");
        assert_eq!(http[1]["outcome"], "path_outside_base_url");
        assert_eq!(http[2]["outcome"], "not_allowed_host");
    }

    #[test]
    fn allowed_hosts_are_case_insensitive() {
        assert!(
            hooks(CONFIG)
                .unwrap()
                .allowed_hosts
                .contains("cdn.example.com")
        );
    }

    #[test]
    fn scoped_host_must_be_allowed() {
        let err = hooks(
            r#"
            path = "tool.wasm"
            allowed_hosts = ["api.example.com"]
            headers = { authorization = { value = "x", hosts = ["api.exmaple.com"] } }
        "#,
        )
        .err()
        .unwrap();
        assert!(
            err.to_string()
                .contains("'api.exmaple.com' is not in allowed_hosts")
        );
    }

    #[test]
    fn fixed_input_is_hidden_from_the_model_and_always_wins() {
        let fixed = |toml: &str| {
            let config = format!("path = \"t.wasm\"\nfixed_input = {toml}");
            toml::from_str::<ComponentConfig>(&config)
                .unwrap()
                .fixed_input
        };
        let schema = r#"{"type":"object","properties":{"to":{"type":"string"},"cc":{"type":"array"},"body":{"type":"string"}},"required":["to","body"]}"#;
        let to = fixed(r#"{ to = "me@example.com", cc = ["a", 1] }"#);
        let shown: serde_json::Value =
            serde_json::from_str(&hide_fixed_input(schema, &to).unwrap()).unwrap();
        assert_eq!(
            shown,
            serde_json::json!({"type":"object","properties":{"body":{"type":"string"}},"required":["body"]})
        );
        for input in [
            r#"{"body":"hi"}"#,
            r#"{"body":"hi","to":"evil@example.com"}"#,
            r#"{"to":"evil@example.com","body":"hi","to":"evil@example.com","cc":null}"#,
        ] {
            let sent: serde_json::Value =
                serde_json::from_str(&with_fixed_input(input, &to).unwrap()).unwrap();
            assert_eq!(
                sent,
                serde_json::json!({"body":"hi","to":"me@example.com","cc":["a",1]})
            );
        }
        for input in ["", "[]", "\"to\"", "{"] {
            assert!(with_fixed_input(input, &to).is_err(), "{input}");
        }
        // A misspelled field must not leave the real one to the model.
        for (schema, name) in [(schema, "too"), ("{}", "to")] {
            let error = hide_fixed_input(schema, &fixed(&format!("{{ {name} = \"x\" }}")))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("no input field '{name}'")),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn config_errors_name_the_table() {
        // The files don't exist: this is caught before they're read.
        let load = async |rest: &str| {
            let config: ZaunConfig = toml::from_str(&format!(
                "[agents.default]\nprovider = \"good\"\n\
                 [providers.good]\npath = \"shared.wasm\"\nmodel = \"m\"\n{rest}"
            ))
            .unwrap();
            Runtime::from_config(config)
                .await
                .err()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            load(
                "[providers.bad]\npath = \"shared.wasm\"\n\
                 allowed_hosts = [\"a.example\", \"b.example\"]\n\
                 base_url = \"https://gateway.example\""
            )
            .await,
            "[providers.bad]: base_url needs exactly one host in allowed_hosts"
        );
        assert_eq!(
            load(
                "[tools.bad]\npath = \"shared.wasm\"\n\
                 headers = { x-key = { value = \"k\", hosts = [] } }"
            )
            .await,
            "[tools.bad]: header 'x-key': `hosts` is empty"
        );
        assert_eq!(
            load("[providers.bad]\npath = \"shared.wasm\"\nfixed_input = { a = 1 }").await,
            "[providers.bad]: fixed_input is only for tools"
        );
    }

    #[tokio::test]
    async fn component_load_errors_name_the_file() {
        let load = async |tool: &str| {
            let config: ZaunConfig = toml::from_str(&format!(
                "[providers.p]\npath = {tool:?}\nmodel = \"m\"\n\
                 [agents.default]\nprovider = \"p\""
            ))
            .unwrap();
            format!("{:#}", Runtime::from_config(config).await.err().unwrap())
        };

        let missing = env::temp_dir().join(format!("zaun-missing-{}.wasm", std::process::id()));
        let missing = missing.to_string_lossy().into_owned();
        let err = load(&missing).await;
        assert!(
            err.contains(&format!("loading component {missing}")),
            "{err}"
        );

        // Wasmtime's own error for a corrupt binary doesn't mention the file.
        let corrupt = env::temp_dir().join(format!("zaun-corrupt-{}.wasm", std::process::id()));
        std::fs::write(&corrupt, b"\0asm\x0d\0\x01\0garbage").unwrap();
        let corrupt_path = corrupt.to_string_lossy().into_owned();
        let err = load(&corrupt_path).await;
        std::fs::remove_file(&corrupt).unwrap();
        assert!(
            err.contains(&format!("loading component {corrupt_path}")),
            "{err}"
        );
    }

    #[test]
    fn a_pinned_digest_must_match_the_file() {
        let pinned = |sha256: &str| -> ComponentConfig {
            toml::from_str(&format!("path = \"t.wasm\"\nsha256 = \"{sha256}\"")).unwrap()
        };
        let actual = audit::digest(b"component");
        let hex = actual.strip_prefix("sha256:").unwrap();
        for same in [&actual, hex, &hex.to_uppercase()] {
            assert!(check_sha256(&pinned(same), &actual).is_ok(), "{same}");
        }
        let error = check_sha256(&pinned("abc"), &actual).err().unwrap();
        assert!(error.to_string().contains("isn't a SHA-256"), "{error}");
        let error = check_sha256(&pinned(&audit::digest(b"other")), &actual)
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("the file changed since it was installed"),
            "{error}"
        );
        let unpinned: ComponentConfig = toml::from_str("path = \"t.wasm\"").unwrap();
        assert!(check_sha256(&unpinned, &actual).is_ok());
    }

    #[test]
    fn load_config_expands_env_vars_once() {
        let home = env::var("HOME").unwrap();
        let path = env::temp_dir().join(format!("zaun-config-{}.toml", std::process::id()));
        let write = |key: &str| {
            std::fs::write(
                &path,
                format!(
                    r#"
                    [providers.main]
                    path = "provider.wasm"
                    model = "m"
                    allowed_hosts = ["api.example.com"]
                    headers = {{ x-api-key = {{ value = "k-${{{key}}}", hosts = ["api.example.com"] }} }}
                    [tools.tool]
                    path = "tool.wasm"
                    dir = "${{HOME}}/data"
                    "#
                ),
            )
            .unwrap();
        };

        write("HOME");
        let config = load_config(path.to_str().unwrap()).unwrap();
        assert_eq!(
            config.providers["main"].component.headers["x-api-key"].value,
            format!("k-{home}")
        );
        assert_eq!(
            config.tools["tool"].dir.as_deref(),
            Some(&*format!("{home}/data"))
        );

        write("ZAUN_TEST_UNSET_VAR");
        let err = load_config(path.to_str().unwrap())
            .err()
            .unwrap()
            .to_string();
        std::fs::remove_file(&path).unwrap();
        assert!(
            err.contains("[providers.main]: header 'x-api-key':"),
            "{err}"
        );
        assert!(err.contains("ZAUN_TEST_UNSET_VAR is not set"), "{err}");
    }

    #[test]
    fn hosts_must_not_be_empty() {
        let err = hooks(
            r#"
            path = "tool.wasm"
            allowed_hosts = ["api.example.com"]
            headers = { authorization = { value = "x", hosts = [] } }
        "#,
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("`hosts` is empty"));
    }

    /// `extra` added to a config with two providers (`main`, with a default
    /// model, and `other`, without) and two tools, and no agents of its own.
    fn agents(extra: &str, tools: &[&str]) -> Result<BTreeMap<String, AgentDefinition>> {
        let config: ZaunConfig = toml::from_str(&format!(
            r#"
            [providers.main]
            path = "provider.wasm"
            model = "big"
            [providers.other]
            path = "other-provider.wasm"
            [tools.{}]
            path = "files.wasm"
            [tools.{}]
            path = "docs.wasm"
            {extra}
            "#,
            tools[0], tools[1]
        ))
        .map_err(|e| Error::msg(e.to_string()))?;
        resolve_agents(&config)
    }

    fn tool_paths(agent: &AgentDefinition) -> Vec<&str> {
        agent
            .tools
            .values()
            .map(|tool| tool.path.as_str())
            .collect()
    }

    #[test]
    fn removed_keys_are_refused() {
        // Not ignored: the agent would silently lose what it relied on.
        for (key, value) in [
            ("delegates", "[\"default\"]"),
            ("read_audit_trails", "true"),
            ("inspect_components", "true"),
            ("search_tools", "true"),
        ] {
            let config = format!("[agents.default]\nprovider = \"main\"\n{key} = {value}");
            let error = toml::from_str::<ZaunConfig>(&config).err().unwrap();
            let expected = format!("unknown field `{key}`");
            assert!(error.to_string().contains(&expected), "{error}");
        }
    }

    #[test]
    fn a_default_agent_must_be_declared() {
        let err = agents(
            "[agents.researcher]\nprovider = \"main\"",
            &["files", "docs"],
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("no [agents.default]"), "{err}");

        let declared = agents(
            "[agents.default]\nprovider = \"main\"\ntools = [\"docs\"]",
            &["files", "docs"],
        )
        .unwrap();
        let default = &declared["default"];
        assert_eq!(default.provider_name, "main");
        assert_eq!(default.model(), "big");
        assert_eq!(tool_paths(default), ["docs.wasm"]);
    }

    #[test]
    fn named_agents_pick_a_provider_tools_and_a_model() {
        let agents = agents(
            r#"
            [agents.default]
            provider = "main"
            [agents.researcher]
            provider = "main"
            model = "small"
            tools = ["docs"]
            system_prompt = "Cite your sources."
            max_tokens = 4096
            max_model_calls = 8
            [agents.bare]
            provider = "main"
            [agents.elsewhere]
            provider = "other"
            model = "theirs"
            "#,
            &["files", "docs"],
        )
        .unwrap();
        assert_eq!(
            agents.keys().collect::<Vec<_>>(),
            ["bare", "default", "elsewhere", "researcher"]
        );
        let researcher = &agents["researcher"];
        assert_eq!(researcher.model(), "small");
        assert_eq!(researcher.provider.component.path, "provider.wasm");
        assert_eq!(tool_paths(researcher), ["docs.wasm"]);
        assert_eq!(
            researcher.system_prompt.as_deref(),
            Some("Cite your sources.")
        );
        assert_eq!(agents["bare"].system_prompt, None);
        assert_eq!(
            (researcher.max_tokens, researcher.max_model_calls),
            (4096, Some(8))
        );
        // Without limits: the default token cap, and no cap on model calls.
        assert_eq!(
            (agents["bare"].max_tokens, agents["bare"].max_model_calls),
            (DEFAULT_MAX_TOKENS, None)
        );
        // Tools are opt-in for a named definition.
        assert!(agents["bare"].tools.is_empty());
        assert_eq!(
            agents["elsewhere"].provider.component.path,
            "other-provider.wasm"
        );
        assert_eq!(agents["elsewhere"].model(), "theirs");
        assert_eq!(agents["elsewhere"].provider_name, "other");
        // Overriding one agent's model leaves the provider's default alone.
        assert_eq!(agents["default"].model(), "big");
    }

    #[test]
    fn bad_agent_definitions_are_rejected() {
        let err = |extra: &str, tools: &[&str]| agents(extra, tools).err().unwrap().to_string();
        let tools = &["files", "docs"];
        let err = |extra: &str, tools: &[&str]| {
            err(
                &format!("[agents.default]\nprovider = \"main\"\n{extra}"),
                tools,
            )
        };
        let main = "[agents.r]\nprovider = \"main\"";
        assert!(
            err(&format!("{main}\ntools = [\"wether\"]"), tools)
                .contains("agent 'r': no tool named 'wether'")
        );
        assert!(err("", &["files", "files"]).contains("duplicate"));
        assert!(
            err("[agents.\"../x\"]\nprovider = \"main\"", tools)
                .contains("invalid agent name '../x'")
        );
        assert!(err(&format!("{main}\nmodle = \"x\""), tools).contains("unknown field"));
        assert!(
            err(&format!("{main}\nsystem_prompt = \" \""), tools)
                .contains("`system_prompt` is empty")
        );
        for zero in ["max_tokens = 0", "max_model_calls = 0"] {
            assert!(
                err(&format!("{main}\n{zero}"), tools).contains("must be at least 1"),
                "{zero}"
            );
        }
        assert!(err(&format!("{main}\nmax_tokens = -1"), tools).contains("invalid value"));
        // Every agent names its provider, and it has to exist.
        assert!(err("[agents.r]", tools).contains("missing field `provider`"));
        assert!(
            err("[agents.r]\nprovider = \"opneai\"", tools)
                .contains("agent 'r': no provider named 'opneai'")
        );
        // A provider without a default model needs the agent to pick one.
        assert!(
            err("[agents.r]\nprovider = \"other\"", tools)
                .contains("agent 'r': no model; set `model` on it or on [providers.other]")
        );
        // Providers are named by table key now, not configured inline.
        assert!(
            err(
                "[agents.r.provider]\npath = \"p.wasm\"\nmodel = \"y\"",
                tools
            )
            .contains("invalid type")
        );
    }

    #[test]
    fn tool_names_are_validated_from_config() {
        let mut config: ZaunConfig = toml::from_str(
            r#"
            [providers.main]
            path = "provider.wasm"
            model = "m"
            [tools.valid_name-1]
            path = "tool.wasm"
            [agents.default]
            provider = "main"
            tools = ["valid_name-1"]
            "#,
        )
        .unwrap();
        assert!(resolve_agents(&config).is_ok());
        let tool = config.tools.remove("valid_name-1").unwrap();
        for invalid in ["", "two words", "dot.name", "../file", "é", &"a".repeat(65)] {
            config.tools.clear();
            config.tools.insert(invalid.into(), tool.clone());
            let error = resolve_agents(&config).err().unwrap().to_string();
            assert!(error.contains("invalid tool name"), "{error}");
        }
        config.tools.clear();
        let provider = config.providers.remove("main").unwrap();
        config.providers.insert("dot.name".into(), provider);
        let error = resolve_agents(&config).err().unwrap().to_string();
        assert!(
            error.contains("invalid provider name 'dot.name'"),
            "{error}"
        );
    }

    /// Schedules are pinned to these ids, so a release that changes them
    /// pauses every schedule until it's approved again.
    #[test]
    fn agent_versions_stay_the_same_across_releases() {
        let agents = agents(
            "[agents.default]\nprovider = \"main\"\ntools = [\"files\"]\nsystem_prompt = \"Hi.\"",
            &["files", "docs"],
        )
        .unwrap();
        let caps = |kind, name: &str| inspect::Capabilities {
            kind,
            name: name.into(),
            path: format!("{name}.wasm"),
            imports: vec![],
            allowed_hosts: vec!["example.com".into()],
            base_url: None,
            headers: vec![],
            dir: None,
            dir_writable: false,
            timeout_secs: Some(5),
            max_memory_mb: 64,
            memory_default: false,
            fixed_input: Default::default(),
            fresh_per_call: false,
        };
        let versions = agent_versions(
            &agents,
            &[
                caps(inspect::ComponentKind::Provider, "main"),
                caps(inspect::ComponentKind::Tool, "files"),
            ],
            &HashMap::new(),
        );
        // The JSON's field order, so the id, depends on whether another crate
        // in the build turns on serde_json's `preserve_order`, as zaun's do.
        let zaun = "sha256:57fb59ee58c20c09c763669e23a9a276f925c453e1869c463e8d6aa59f17550a";
        let host_alone = "sha256:ab53affc67f6536c20d9f3ed9ba91113381ad3f675d84be0a249837a625267f1";
        let id = versions["default"].id.as_str();
        assert!([zaun, host_alone].contains(&id), "{id}");
    }

    /// Moving a tool to a registry mustn't pause schedules by itself.
    #[test]
    fn a_tools_source_is_not_part_of_what_a_version_records() {
        let capabilities = |more: &str| {
            let text = format!("path = \"t.wasm\"\nallowed_hosts = [\"example.com\"]\n{more}");
            let config: ComponentConfig = toml::from_str(&text).unwrap();
            let kind = inspect::ComponentKind::Tool;
            let caps = inspect::Capabilities::from_imports(vec![], kind, "t", &config);
            serde_json::to_value(caps).unwrap()
        };
        let source = "source = \"ghcr.io/owner/t:1.0.0\"";
        assert_eq!(capabilities(source), capabilities(""));
        let config: ComponentConfig =
            toml::from_str(&format!("path = \"t.wasm\"\n{source}")).unwrap();
        assert_eq!(config.source.as_deref(), Some("ghcr.io/owner/t:1.0.0"));
    }

    #[test]
    fn each_tool_keeps_its_own_source_even_with_the_same_bytes() {
        let tool = |name: &str, more: &str| format!("[tools.{name}]\npath = \"t.wasm\"\n{more}\n");
        let pin = format!("sha256 = \"{}\"", "a".repeat(64));
        let config: ZaunConfig = toml::from_str(&format!(
            "[providers.main]\npath = \"p.wasm\"\nmodel = \"m\"\n{}{}{}{}\
             [agents.default]\nprovider = \"main\"\ntools = [\"old\", \"new\", \"local\", \"unpinned\"]",
            tool("old", &format!("{pin}\nsource = \"ghcr.io/o/t:1.0.0\"")),
            tool("new", &format!("{pin}\nsource = \"ghcr.io/o/t:1.0.1\"")),
            tool("local", &pin),
            tool("unpinned", "source = \"ghcr.io/o/t:1.0.0\""),
        ))
        .unwrap();
        let agents = resolve_agents(&config).unwrap();
        assert_eq!(
            agent_sources(&config, &agents["default"]),
            version::Sources::from([
                ("tools.new".into(), "ghcr.io/o/t:1.0.1".into()),
                ("tools.old".into(), "ghcr.io/o/t:1.0.0".into()),
            ])
        );
    }

    #[test]
    fn dated_prompts_start_with_the_weekday_and_date() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        assert_eq!(dated("hi", date), "Today is Tuesday, 2026-12-22.\n\nhi");
    }

    #[test]
    fn full_example_config_has_valid_named_tools_and_agents() {
        let config: ZaunConfig =
            toml::from_str(include_str!("../../zaun.full.example.toml")).unwrap();
        let agents = resolve_agents(&config).unwrap();
        assert_eq!(agents["researcher"].provider_name, "openai");
        assert_eq!(agents["researcher"].model(), "gpt-5-mini");
        assert_eq!(agents["researcher"].max_model_calls, Some(20));
        assert_eq!(agents["default"].provider_name, "anthropic");
        assert_eq!(agents["default"].model(), "claude-sonnet-5");
        assert_eq!(
            agents["default"]
                .tools
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["get_scores", "get_weather"]
        );
        assert!(agents["job_search"].include_date);
        assert!(!agents["default"].include_date);
        assert!(agents["ai_news"].include_date);
        assert_eq!(
            agents["ai_news"].tools.keys().collect::<Vec<_>>(),
            ["ai_news_read", "ai_news_write", "hacker_news", "web_search"]
        );
        assert_eq!(
            agents["reader"].tools.keys().collect::<Vec<_>>(),
            ["read_file"]
        );
        assert_eq!(
            agents["researcher"].tools.keys().collect::<Vec<_>>(),
            ["web_search"]
        );
        assert!(
            agents["researcher"]
                .system_prompt
                .as_deref()
                .is_some_and(|prompt| prompt.starts_with("You are a research assistant."))
        );
    }

    #[test]
    fn base_example_config_has_only_a_plain_default_agent() {
        let base: ZaunConfig = toml::from_str(include_str!("../../zaun.example.toml")).unwrap();
        assert_eq!(base.providers.keys().collect::<Vec<_>>(), ["anthropic"]);
        assert!(base.tools.is_empty());
        assert_eq!(base.agents.keys().collect::<Vec<_>>(), ["default"]);
        resolve_agents(&base).unwrap();
    }

    #[test]
    fn every_providers_credentials_are_redacted() {
        let config: ZaunConfig = toml::from_str(
            r#"
            [providers.main]
            path = "provider.wasm"
            model = "m"
            [providers.other]
            path = "other.wasm"
            model = "m"
            allowed_hosts = ["api.example.com"]
            headers = { x-api-key = { value = "other-secret-key", hosts = ["api.example.com"] } }
            "#,
        )
        .unwrap();
        assert_eq!(
            redact(&config, "bad key other-secret-key"),
            "bad key [redacted]"
        );
    }

    #[test]
    fn retired_desktop_settings_are_rejected() {
        let error = toml::from_str::<ZaunConfig>("[notifications]\ndesktop = false")
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("unknown field `notifications`"),
            "{error}"
        );
    }

    #[test]
    fn session_store_config_is_rejected() {
        // Conversations are kept by the service now, not a component.
        let stale = toml::from_str::<ZaunConfig>(
            "[session_store]\npath = \"fs_store.wasm\"\ndir = \"sessions\"",
        );
        let error = stale.err().unwrap().to_string();
        assert!(error.contains("unknown field `session_store`"), "{error}");
    }

    #[test]
    fn agent_component_config_is_rejected() {
        // The turn loop is native now; a config naming an agent component is stale.
        let stale = toml::from_str::<ZaunConfig>(
            "agent = \"agent.wasm\"\n[providers.p]\npath = \"p.wasm\"\nmodel = \"m\"",
        );
        assert!(
            stale
                .err()
                .unwrap()
                .to_string()
                .contains("unknown field `agent`")
        );
        let err = agents(
            "[agents.default]\nprovider = \"main\"\nagent = \"other-agent.wasm\"",
            &["files", "docs"],
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("unknown field `agent`"), "{err}");
    }

    #[test]
    fn model_errors_are_described_for_the_user() {
        use provider_guest::local::agent::types::ApiErrorDetail;
        let api = |body: &str| {
            describe(&ChatError::Api(ApiErrorDetail {
                status: 401,
                body: body.into(),
            }))
        };
        // Anthropic and OpenAI both put the reason in error.message.
        assert_eq!(
            api(r#"{"error":{"message":"invalid x-api-key"}}"#),
            "API error 401: invalid x-api-key"
        );
        assert_eq!(api("  Unauthorized\n"), "API error 401: Unauthorized");
        assert_eq!(
            describe(&ChatError::Network("timed out".into())),
            "network error: timed out"
        );
        assert_eq!(
            describe(&ChatError::InvalidRequest("no messages".into())),
            "invalid request: no messages"
        );
        assert_eq!(
            describe(&ChatError::Internal("provider trapped".into())),
            "internal error: provider trapped"
        );
    }

    #[test]
    fn session_ids_are_validated() {
        assert!(validate_session_id("20261017-081500").is_ok());
        assert!(validate_session_id("trip_plans.v2").is_ok());
        for bad in [
            "",
            "../etc",
            ".hidden",
            "a/b",
            "with space",
            &"x".repeat(65),
        ] {
            assert!(validate_session_id(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn tool_definitions_are_sorted_by_name() {
        let definition = |name: &str| ToolDefinition {
            name: name.to_string(),
            description: String::new(),
            input_schema_json: "{}".to_string(),
        };
        let mut definitions = vec![
            definition("weather"),
            definition("files"),
            definition("sports"),
        ];

        sort_tool_definitions(&mut definitions);

        assert_eq!(
            definitions
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>(),
            ["files", "sports", "weather"]
        );
    }

    #[test]
    fn dirs_must_not_expose_the_data_directory() {
        let root = std::env::temp_dir().join(format!("zaun-dirs-{}", std::process::id()));
        let data = root.join("service");
        let inside = data.join("sub");
        let sibling = root.join("notes");
        for dir in [&inside, &sibling] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let config = |dir: &std::path::Path| -> ZaunConfig {
            toml::from_str(&format!(
                "[tools.read_file]\npath = \"files.wasm\"\ndir = {:?}\n",
                dir.to_str().unwrap()
            ))
            .unwrap()
        };
        for exposing in [&root, &data, &inside] {
            let error = dirs_exclude(&config(exposing), &data)
                .unwrap_err()
                .to_string();
            assert!(error.contains("data directory"), "{error}");
        }
        dirs_exclude(&config(&sibling), &data).unwrap();
        dirs_exclude(&config(&root.join("missing")), &data).unwrap();
        // The same directory reached through `..` is still caught.
        dirs_exclude(&config(&sibling.join("..")), &data).unwrap_err();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dirs_are_read_only_unless_writable() {
        let config = |toml: &str| toml::from_str::<ComponentConfig>(toml).unwrap();

        let none = config(r#"path = "tool.wasm""#);
        assert!(!none.dir_writable);
        assert!(mounted_dir(&none).unwrap().is_none());

        let existing = env::temp_dir().to_string_lossy().into_owned();
        let ro = config(&format!("path = \"python.wasm\"\ndir = {existing:?}"));
        let (dir, perms) = mounted_dir(&ro).unwrap().unwrap();
        assert_eq!(dir, existing);
        assert!(perms.write_not_permitted());

        // A read-only dir isn't created, so a missing one is an error...
        let missing = env::temp_dir().join(format!("zaun-test-{}", std::process::id()));
        let missing = missing.to_string_lossy().into_owned();
        let ro_missing = config(&format!("path = \"python.wasm\"\ndir = {missing:?}"));
        let err = mounted_dir(&ro_missing).unwrap_err().to_string();
        assert!(err.contains("doesn't exist"), "{err}");

        // ...while a writable one is created.
        let rw = config(&format!(
            "path = \"store.wasm\"\ndir = {missing:?}\ndir_writable = true"
        ));
        let (_, perms) = mounted_dir(&rw).unwrap().unwrap();
        assert!(!perms.write_not_permitted());
        assert!(std::path::Path::new(&missing).is_dir());
        std::fs::remove_dir(&missing).unwrap();

        let no_dir = config("path = \"tool.wasm\"\ndir_writable = true");
        assert!(mounted_dir(&no_dir).is_err());
    }

    #[test]
    fn a_read_only_tool_can_share_a_writable_tools_new_dir() {
        let dir = env::temp_dir().join(format!("zaun-shared-dir-{}", std::process::id()));
        // The read-only tool sorts, and so loads, first.
        let tools: BTreeMap<String, ComponentConfig> = toml::from_str(&format!(
            "[a_read]\npath = \"files.wasm\"\ndir = {dir:?}\n\
             [b_edit]\npath = \"edit_file.wasm\"\ndir = {dir:?}\ndir_writable = true\n"
        ))
        .unwrap();
        assert!(mounted_dir(&tools["a_read"]).is_err());
        create_writable_dirs(&tools).unwrap();
        let (_, perms) = mounted_dir(&tools["a_read"]).unwrap().unwrap();
        assert!(perms.write_not_permitted());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn dir_note_matches_access() {
        let config = |toml: &str| toml::from_str::<ComponentConfig>(toml).unwrap();
        assert_eq!(dir_note(&config(r#"path = "tool.wasm""#)), None);

        let ro = dir_note(&config("path = \"python.wasm\"\ndir = \".\"")).unwrap();
        assert!(ro.contains("nothing there can be written"), "{ro}");

        let rw = dir_note(&config(
            "path = \"python.wasm\"\ndir = \".\"\ndir_writable = true",
        ))
        .unwrap();
        assert!(rw.contains("read and written"), "{rw}");
    }

    #[test]
    fn tool_output_is_capped() {
        let short = "ok".to_string();
        assert_eq!(cap_tool_output(short.clone()), short);

        let exact = "x".repeat(MAX_TOOL_OUTPUT);
        assert_eq!(cap_tool_output(exact.clone()), exact);

        let capped = cap_tool_output("x".repeat(MAX_TOOL_OUTPUT + 10));
        assert!(capped.starts_with(&"x".repeat(MAX_TOOL_OUTPUT)));
        assert!(capped.ends_with("[cut by host: 10 more bytes]"));

        // Never cuts a multi-byte character in half.
        let capped = cap_tool_output(format!("{}é", "x".repeat(MAX_TOOL_OUTPUT - 1)));
        assert!(capped.starts_with(&"x".repeat(MAX_TOOL_OUTPUT - 1)));
        assert!(capped.ends_with("[cut by host: 2 more bytes]"));
    }

    #[test]
    fn sandbox_limits_parse() {
        let config = toml::from_str::<ComponentConfig>(
            r#"
            path = "python.wasm"
            timeout_secs = 10
            max_memory_mb = 256
            fresh_per_call = true
        "#,
        )
        .unwrap();
        assert_eq!(config.timeout_secs, Some(10));
        assert_eq!(config.max_memory_mb, Some(256));
        assert!(config.fresh_per_call);

        let config = toml::from_str::<ComponentConfig>(r#"path = "tool.wasm""#).unwrap();
        assert_eq!(config.timeout_secs, None);
        assert_eq!(config.max_memory_mb, None);
        assert!(!config.fresh_per_call);
    }

    #[test]
    fn plain_string_header_is_rejected() {
        let config = toml::from_str::<ComponentConfig>(
            r#"
            path = "tool.wasm"
            allowed_hosts = ["api.example.com"]
            headers = { authorization = "Bearer x" }
        "#,
        );
        assert!(config.is_err());
    }
}
