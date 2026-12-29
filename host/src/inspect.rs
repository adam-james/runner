//! What a configured provider or tool can do: what its component imports,
//! and what its config lets the host give it. For showing people before
//! they rely on it, never for enforcement, which `SandboxHooks` and
//! `sandbox_store` do.

use std::collections::BTreeMap;

use wasmtime::Engine;
use wasmtime::component::Component;

use super::ComponentConfig;

/// Whether a component is a provider or a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentKind {
    Provider,
    Tool,
}

impl std::fmt::Display for ComponentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Provider => "provider",
            Self::Tool => "tool",
        })
    }
}

/// A header the host adds to a component's requests. Only its name: the
/// value is a credential, so it never leaves the host.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HeaderGrant {
    pub name: String,
    pub hosts: Vec<String>,
}

/// A configured component's capabilities, from its imports and config.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Capabilities {
    pub kind: ComponentKind,
    /// The `[tools.<name>]` or `[providers.<name>]` key.
    pub name: String,
    pub path: String,
    /// The interfaces the component imports, e.g.
    /// `wasi:http/outgoing-handler@0.2.6`, sorted.
    pub imports: Vec<String>,
    pub allowed_hosts: Vec<String>,
    /// Where requests to its allowed host are sent instead, if anywhere.
    /// Left out when unset, so agent versions from before it existed stay
    /// the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub headers: Vec<HeaderGrant>,
    pub dir: Option<String>,
    pub dir_writable: bool,
    pub timeout_secs: Option<u64>,
    /// The memory cap its stores get: its config's, or the default.
    pub max_memory_mb: u64,
    /// Whether `max_memory_mb` is the default because its config sets none.
    pub memory_default: bool,
    pub fresh_per_call: bool,
    /// Input fields the host sets on every call. Left out when there are
    /// none, like `base_url`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fixed_input: BTreeMap<String, serde_json::Value>,
}

impl Capabilities {
    pub(crate) fn new(
        engine: &Engine,
        component: &Component,
        kind: ComponentKind,
        name: &str,
        config: &ComponentConfig,
    ) -> Self {
        let imports = component
            .component_type()
            .imports(engine)
            .map(|(name, _)| name.to_string())
            .collect();
        Self::from_imports(imports, kind, name, config)
    }

    /// `new`, from the names a component imports, without compiling it.
    pub(crate) fn from_imports(
        mut imports: Vec<String>,
        kind: ComponentKind,
        name: &str,
        config: &ComponentConfig,
    ) -> Self {
        imports.sort();
        Self {
            kind,
            name: name.to_string(),
            path: config.path.clone(),
            imports,
            allowed_hosts: config.allowed_hosts.clone(),
            base_url: config.base_url.clone(),
            headers: config
                .headers
                .iter()
                .map(|(name, header)| HeaderGrant {
                    name: name.clone(),
                    hosts: header.hosts.clone(),
                })
                .collect(),
            dir: config.dir.clone(),
            dir_writable: config.dir_writable,
            timeout_secs: config.timeout_secs,
            max_memory_mb: crate::memory_cap_mb(config),
            memory_default: config.max_memory_mb.is_none(),
            fresh_per_call: config.fresh_per_call,
            fixed_input: config.fixed_input.clone(),
        }
    }

    fn imports_interface(&self, package: &str) -> bool {
        self.imports
            .iter()
            .any(|import| import.starts_with(&format!("{package}/")))
    }

    /// Whether it can make HTTP requests at all: it has to import
    /// `wasi:http` and be allowed at least one host.
    pub fn has_network(&self) -> bool {
        !self.allowed_hosts.is_empty() && self.imports_interface("wasi:http")
    }

    /// Its allowed hosts, and where requests to them go if that's elsewhere.
    pub fn destinations(&self) -> Vec<String> {
        self.allowed_hosts
            .iter()
            .map(|host| match &self.base_url {
                Some(url) => format!("{host} (sent to {url})"),
                None => host.clone(),
            })
            .collect()
    }

    /// The hosts it can reach, in plain words.
    pub fn network(&self) -> String {
        if self.has_network() {
            format!("can reach {}", self.destinations().join(", "))
        } else if !self.allowed_hosts.is_empty() {
            "no network access (hosts are allowed, but it doesn't import wasi:http)".into()
        } else {
            "no network access".into()
        }
    }

    /// The headers the host adds for it, by name; `None` without any.
    pub fn header_note(&self) -> Option<String> {
        if self.headers.is_empty() || !self.has_network() {
            return None;
        }
        // Group headers by where they go, so one credential reads as one clause.
        let mut groups: Vec<(&[String], Vec<&str>)> = Vec::new();
        for header in &self.headers {
            match groups.iter_mut().find(|(hosts, _)| *hosts == header.hosts) {
                Some((_, names)) => names.push(&header.name),
                None => groups.push((&header.hosts, vec![&header.name])),
            }
        }
        let clauses: Vec<String> = groups
            .into_iter()
            .map(|(hosts, names)| {
                let what = match names.as_slice() {
                    [name] => format!("{} {name} header", article(name)),
                    names => format!("{} headers", names.join(", ")),
                };
                let mut sorted = hosts.to_vec();
                sorted.sort();
                let mut allowed = self.allowed_hosts.clone();
                allowed.sort();
                if sorted == allowed {
                    format!("gets {what} there")
                } else {
                    format!("gets {what} for {}", hosts.join(", "))
                }
            })
            .collect();
        Some(clauses.join("; "))
    }

    /// Its filesystem access, in plain words.
    pub fn files(&self) -> String {
        match (&self.dir, self.dir_writable) {
            (None, _) => "no filesystem access".into(),
            (Some(dir), false) => format!("reads {dir}"),
            (Some(dir), true) => format!("reads and writes {dir}"),
        }
    }

    /// Its limits, e.g. `timeout 10s · memory 256 MiB`.
    pub fn limits(&self) -> String {
        let mut limits = Vec::new();
        if let Some(secs) = self.timeout_secs {
            limits.push(format!("timeout {secs}s"));
        }
        limits.push(format!(
            "memory {} MiB{}",
            self.max_memory_mb,
            if self.memory_default {
                " (default)"
            } else {
                ""
            }
        ));
        if self.fresh_per_call {
            limits.push("fresh instance per call".into());
        }
        limits.join(" · ")
    }

    /// The input fields the host sets, e.g. `to = "me@example.com"`; `None`
    /// without any.
    pub fn fixed_note(&self) -> Option<String> {
        let fields: Vec<_> = self
            .fixed_input
            .iter()
            .map(|(name, value)| format!("{name} = {value}"))
            .collect();
        (!fields.is_empty()).then(|| fields.join(", "))
    }

    /// One line: `can reach api.tavily.com; gets an authorization header
    /// there; no filesystem access`.
    pub fn summary(&self) -> String {
        let mut parts = vec![self.network()];
        parts.extend(self.header_note());
        parts.push(self.files());
        parts.extend(self.fixed_note().map(|note| format!("always gets {note}")));
        parts.join("; ")
    }

    /// The full description `zaun tools inspect` prints, one field per
    /// line.
    pub fn describe(&self) -> String {
        let mut lines = vec![
            format!("{} {}", self.kind, self.name),
            format!("  {:<10} {}", "component", self.path),
            format!("  {:<10} {}", "summary", self.summary()),
            format!(
                "  {:<10} {}",
                "network",
                if self.allowed_hosts.is_empty() {
                    "none".to_string()
                } else {
                    self.destinations().join(", ")
                }
            ),
        ];
        if self.headers.is_empty() {
            lines.push(format!("  {:<10} none", "headers"));
        }
        for header in &self.headers {
            lines.push(format!(
                "  {:<10} {} → {} (value kept by the host)",
                "headers",
                header.name,
                header.hosts.join(", ")
            ));
        }
        lines.push(format!("  {:<10} {}", "files", self.files()));
        lines.push(format!("  {:<10} {}", "limits", self.limits()));
        if let Some(note) = self.fixed_note() {
            lines.push(format!("  {:<10} {note}", "fixed"));
        }
        if self.imports_interface("wasi:sockets") {
            lines.push(format!(
                "  {:<10} imports wasi:sockets, which isn't linked: any use is refused and recorded",
                "sockets"
            ));
        }
        lines.push(format!("  {:<10} {}", "imports", self.imports.join(", ")));
        lines.join("\n")
    }
}

/// "a" or "an" for a header name, by how it's said: `an authorization`,
/// `an x-api-key`, `a cookie`.
fn article(name: &str) -> &'static str {
    match name.chars().next() {
        Some('a' | 'e' | 'i' | 'o' | 'u' | 'x' | 'A' | 'E' | 'I' | 'O' | 'U' | 'X') => "an",
        _ => "a",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search() -> Capabilities {
        Capabilities {
            kind: ComponentKind::Tool,
            name: "web_search".into(),
            path: "search.wasm".into(),
            imports: vec![
                "wasi:http/outgoing-handler@0.2.6".into(),
                "wasi:io/streams@0.2.6".into(),
            ],
            allowed_hosts: vec!["api.tavily.com".into()],
            base_url: None,
            headers: vec![HeaderGrant {
                name: "authorization".into(),
                hosts: vec!["api.tavily.com".into()],
            }],
            dir: None,
            dir_writable: false,
            timeout_secs: None,
            max_memory_mb: crate::DEFAULT_MAX_MEMORY_MB,
            memory_default: true,
            fresh_per_call: false,
            fixed_input: BTreeMap::new(),
        }
    }

    #[test]
    fn summary_names_hosts_headers_and_files() {
        assert_eq!(
            search().summary(),
            "can reach api.tavily.com; gets an authorization header there; no filesystem access"
        );
    }

    #[test]
    fn base_url_is_shown_and_only_serialized_when_set() {
        let mut caps = search();
        // Otherwise every agent version would change, pausing schedules.
        let json = serde_json::to_value(&caps).unwrap();
        assert!(json.get("base_url").is_none(), "{json}");
        assert_eq!(serde_json::from_value::<Capabilities>(json).unwrap(), caps);

        caps.headers.clear();
        caps.base_url = Some("http://gateway.internal/tavily".into());
        let json = serde_json::to_value(&caps).unwrap();
        assert_eq!(json["base_url"], "http://gateway.internal/tavily");
        assert_eq!(
            caps.summary(),
            "can reach api.tavily.com (sent to http://gateway.internal/tavily); \
             no filesystem access"
        );
    }

    #[test]
    fn fixed_input_is_shown_and_only_serialized_when_set() {
        let mut caps = search();
        let json = serde_json::to_value(&caps).unwrap();
        assert!(json.get("fixed_input").is_none(), "{json}");
        caps.fixed_input
            .insert("to".into(), "me@example.com".into());
        let json = serde_json::to_value(&caps).unwrap();
        assert_eq!(json["fixed_input"]["to"], "me@example.com");
        assert!(
            caps.summary()
                .ends_with(r#"; always gets to = "me@example.com""#),
            "{}",
            caps.summary()
        );
        assert!(
            caps.describe()
                .contains(r#"fixed      to = "me@example.com""#)
        );
    }

    #[test]
    fn headers_sent_to_only_some_hosts_say_which() {
        let mut caps = search();
        caps.allowed_hosts.push("tavily.com".into());
        caps.headers.push(HeaderGrant {
            name: "x-trace".into(),
            hosts: vec!["api.tavily.com".into()],
        });
        assert_eq!(
            caps.header_note().as_deref(),
            Some("gets authorization, x-trace headers for api.tavily.com")
        );
    }

    #[test]
    fn hosts_without_wasi_http_are_no_network() {
        let mut caps = search();
        caps.imports
            .retain(|import| !import.starts_with("wasi:http/"));
        caps.dir = Some("/data".into());
        assert_eq!(
            caps.summary(),
            "no network access (hosts are allowed, but it doesn't import wasi:http); \
             reads /data"
        );
    }

    #[test]
    fn unset_memory_cap_reports_the_default() {
        assert!(
            search().describe().contains(&format!(
                "memory {} MiB (default)",
                crate::DEFAULT_MAX_MEMORY_MB
            )),
            "{}",
            search().describe()
        );
    }

    #[test]
    fn describe_lists_limits_and_never_header_values() {
        let mut caps = search();
        caps.dir = Some("/scratch".into());
        caps.dir_writable = true;
        caps.timeout_secs = Some(10);
        caps.max_memory_mb = 256;
        caps.memory_default = false;
        caps.fresh_per_call = true;
        let text = caps.describe();
        assert!(text.starts_with("tool web_search\n"), "{text}");
        assert!(text.contains("reads and writes /scratch"), "{text}");
        assert!(
            text.contains("timeout 10s · memory 256 MiB · fresh instance per call"),
            "{text}"
        );
        assert!(
            text.contains("authorization → api.tavily.com (value kept by the host)"),
            "{text}"
        );
    }
}
