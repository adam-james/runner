//! What the config's tools are, for `zaun tools search`, and what an
//! agent definition could reach, for `zaun agents add` to show
//! before the definition is saved: its provider and tools, from the config and
//! its components' imports. Also which providers it has, for `zaun init`. Like `inspect`, for people to read, never for
//! enforcement.

use std::collections::{BTreeMap, BTreeSet};

use wasmtime::{Error, Result};

use crate::inspect::{Capabilities, ComponentKind};
use crate::{AgentDefinition, ComponentConfig, ZaunConfig};

/// Checks the config `text` as the daemon would, without its env vars or
/// compiling anything, and describes what `agent` could reach. Component
/// files are read, and must match their pinned SHA-256.
pub async fn agent(text: &str, agent: &str) -> Result<String> {
    Ok(agent_with(text, agent, &BTreeMap::new()).await?.text)
}

/// What an agent could reach, and exactly which files that was read from.
/// Two are equal only if both are the same, so a rebuilt component that
/// reaches the same things still counts as changed.
#[derive(Debug, PartialEq)]
pub struct Review {
    pub text: String,
    /// Each component's SHA-256, from the same read as its access.
    digests: BTreeMap<(bool, String), String>,
}

/// `agent`, with the bytes of tools that aren't saved yet, by name. They're
/// marked as new.
pub async fn agent_with(
    text: &str,
    agent: &str,
    new: &BTreeMap<String, Vec<u8>>,
) -> Result<Review> {
    review(text, agent, new, None).await
}

/// `agent_with`, with the name and bytes of a provider that isn't saved yet.
async fn review(
    text: &str,
    agent: &str,
    new: &BTreeMap<String, Vec<u8>>,
    provider: Option<(&str, &[u8])>,
) -> Result<Review> {
    let config: ZaunConfig =
        toml::from_str(text).map_err(|e| Error::msg(format!("parsing config: {e}")))?;
    let agents = crate::resolve_agents(&config)?;
    let definition = agents
        .get(agent)
        .ok_or_else(|| Error::msg(format!("no agent named '{agent}'")))?;
    let mut needed = vec![(
        ComponentKind::Provider,
        &definition.provider_name,
        &definition.provider.component,
    )];
    needed.extend(
        definition
            .tools
            .iter()
            .map(|(tool, component)| (ComponentKind::Tool, tool, component)),
    );
    let mut components = Components::new();
    let mut digests = BTreeMap::new();
    for (kind, name, component) in needed {
        let key = (kind == ComponentKind::Tool, name.clone());
        let unsaved = if key.0 {
            new.get(name).map(Vec::as_slice)
        } else {
            unsaved(provider, name)
        };
        let (digest, caps) = match unsaved {
            Some(bytes) => (
                crate::audit::digest(bytes),
                examine(kind, name, component, bytes)?,
            ),
            None => {
                let (bytes, caps) = read(kind, name, component).await?;
                (crate::audit::digest(&bytes), caps)
            }
        };
        digests.insert(key.clone(), digest);
        components.insert(key, caps);
    }
    let mut out = describe(agent, definition, &components, new);

    // Everything at once.
    let all: Vec<&Capabilities> = components.values().collect();
    let hosts: BTreeSet<_> = all
        .iter()
        .filter(|caps| caps.has_network())
        .flat_map(|caps| caps.destinations())
        .collect();
    let headers: BTreeSet<_> = all
        .iter()
        .filter(|caps| caps.has_network())
        .flat_map(|caps| &caps.headers)
        .map(|header| format!("{} → {}", header.name, header.hosts.join(", ")))
        .collect();
    let files: BTreeSet<_> = all
        .iter()
        .filter(|caps| caps.dir.is_some())
        .map(|caps| caps.files())
        .collect();
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "none".to_string()
        } else {
            items.join("\n           ")
        }
    };
    out += &format!(
        "\nIn all:\n  Network: {}\n  Headers: {}\n  Files:   {}\n",
        list(hosts.into_iter().collect()),
        list(headers.into_iter().collect()),
        list(files.into_iter().collect()),
    );
    Ok(Review { text: out, digests })
}

/// The bytes of the provider `name`, if it's the one that isn't saved yet.
fn unsaved<'a>(provider: Option<(&str, &'a [u8])>, name: &str) -> Option<&'a [u8]> {
    provider
        .filter(|(new, _)| *new == name)
        .map(|(_, bytes)| bytes)
}

/// Checks the agent and the provider `name` in the config `text`. The
/// provider's component file has to be readable, match its pinned SHA-256 and
/// be a component, even if the agent uses another: the daemon loads them all.
/// `bytes` is that file if it isn't saved yet.
pub async fn setup(text: &str, agent: &str, name: &str, bytes: Option<&[u8]>) -> Result<()> {
    let new = bytes.map(|bytes| (name, bytes));
    review(text, agent, &BTreeMap::new(), new).await?;
    let config: ZaunConfig =
        toml::from_str(text).map_err(|e| Error::msg(format!("parsing config: {e}")))?;
    let provider = config
        .providers
        .get(name)
        .ok_or_else(|| Error::msg(format!("no provider named '{name}'")))?;
    match bytes {
        Some(bytes) => {
            examine(ComponentKind::Provider, name, &provider.component, bytes)?;
        }
        None => {
            read(ComponentKind::Provider, name, &provider.component).await?;
        }
    }
    Ok(())
}

/// A provider in a config.
#[derive(Clone, Debug, PartialEq)]
pub struct Provider {
    pub name: String,
    /// The component file.
    pub path: String,
    pub model: Option<String>,
    /// The env vars its headers refer to, which hold its credentials.
    pub keys: Vec<String>,
}

/// What a config has to choose from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Configured {
    pub providers: Vec<Provider>,
    /// The default agent's provider and the model it overrides that
    /// provider's with, if there is a default agent.
    pub default_agent: Option<(String, Option<String>)>,
    /// Every env var the config refers to, all of which the daemon needs set
    /// to start.
    pub env_vars: Vec<String>,
}

/// The env vars that `values` refer to, sorted and deduplicated.
fn env_vars<'a>(values: impl Iterator<Item = &'a String>) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for value in values {
        names.extend(crate::install::env_vars(value)?);
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Reads the providers in the config `text`, without its env vars or files.
pub fn configured(text: &str) -> Result<Configured> {
    let config: ZaunConfig =
        toml::from_str(text).map_err(|e| Error::msg(format!("parsing config: {e}")))?;
    // Everything the daemon expands when it starts, used or not.
    let mut all = Vec::new();
    for (entry, component) in crate::config_entries(&config) {
        let headers = component.headers.values().map(|header| &header.value);
        all.extend(
            env_vars(headers.chain(&component.dir))
                .map_err(|e| Error::msg(format!("{entry}: {e}")))?,
        );
    }
    all.sort();
    all.dedup();
    let providers = config
        .providers
        .iter()
        .map(|(name, provider)| {
            Ok(Provider {
                name: name.clone(),
                path: provider.component.path.clone(),
                model: provider.model.clone(),
                keys: env_vars(provider.component.headers.values().map(|h| &h.value))?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Configured {
        providers,
        default_agent: config
            .agents
            .get(crate::DEFAULT_AGENT)
            .map(|agent| (agent.provider.clone(), agent.model.clone())),
        env_vars: all,
    })
}

/// A tool in the config, as `tools` found it.
#[derive(Debug, serde::Serialize)]
pub struct Installed {
    pub name: String,
    /// Its component's own words, so not to be trusted; `None` if asking it
    /// failed.
    pub description: Option<String>,
    /// The component file's digest.
    pub sha256: Option<String>,
    pub capabilities: Option<Capabilities>,
    /// Why the component couldn't be read or isn't the pinned one. It isn't
    /// asked to describe itself then.
    pub problem: Option<String>,
}

/// Every tool the config `text` declares. One whose component is missing or
/// has changed is still listed, with the problem.
pub async fn tools(text: &str) -> Result<Vec<Installed>> {
    let config: ZaunConfig =
        toml::from_str(text).map_err(|e| Error::msg(format!("parsing config: {e}")))?;
    let mut tools = Vec::new();
    for (name, component) in &config.tools {
        tools.push(match read(ComponentKind::Tool, name, component).await {
            Ok((bytes, capabilities)) => Installed {
                name: name.clone(),
                description: crate::component::purpose(&bytes).await,
                sha256: Some(crate::audit::digest(&bytes)),
                capabilities: Some(capabilities),
                problem: None,
            },
            Err(e) => Installed {
                name: name.clone(),
                description: None,
                sha256: None,
                capabilities: None,
                problem: Some(e.to_string()),
            },
        });
    }
    Ok(tools)
}

/// The component's file, checked against its pinned SHA-256, and what it can
/// reach.
async fn read(
    kind: ComponentKind,
    name: &str,
    component: &ComponentConfig,
) -> Result<(Vec<u8>, Capabilities)> {
    let path = component.path.clone();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(path))
        .await
        .map_err(|e| Error::msg(e.to_string()))?
        .map_err(|e| Error::msg(format!("reading {kind} {name} ({}): {e}", component.path)))?;
    let capabilities = examine(kind, name, component, &bytes)?;
    Ok((bytes, capabilities))
}

/// What a component's `bytes`, checked against its pinned SHA-256, can reach.
fn examine(
    kind: ComponentKind,
    name: &str,
    component: &ComponentConfig,
    bytes: &[u8],
) -> Result<Capabilities> {
    crate::check_sha256(component, &crate::audit::digest(bytes))?;
    let imports = crate::component::imports(bytes)
        .map_err(|e| Error::msg(format!("{kind} {name} ({}): {e}", component.path)))?;
    Ok(Capabilities::from_imports(imports, kind, name, component))
}

/// Components' capabilities by whether they're a tool, and name.
type Components = BTreeMap<(bool, String), Capabilities>;

/// One agent's own reach, a field per line.
fn describe(
    name: &str,
    definition: &AgentDefinition,
    components: &Components,
    new: &BTreeMap<String, Vec<u8>>,
) -> String {
    let provider = &components[&(false, definition.provider_name.clone())];
    let prompt = match &definition.system_prompt {
        None => format!("the default, {:?}", crate::DEFAULT_SYSTEM_PROMPT),
        // All of it, with line breaks escaped so it can't pass for the lines
        // below it.
        Some(text) => format!("{text:?}"),
    };
    let tools = if definition.tools.is_empty() {
        "none".to_string()
    } else {
        definition
            .tools
            .keys()
            .map(|name| {
                format!(
                    "{name}{}: {}",
                    if new.contains_key(name) { " (new)" } else { "" },
                    components[&(true, name.clone())].summary()
                )
            })
            .collect::<Vec<_>>()
            .join("\n             ")
    };
    let mut limits = vec![format!("max_tokens {}", definition.max_tokens)];
    if let Some(calls) = definition.max_model_calls {
        limits.push(format!("max_model_calls {calls}"));
    }
    if definition.include_date {
        limits.push("the date starts each prompt".into());
    }
    format!(
        "Agent '{name}'\n  Model:      {} from provider {}: {}\n  Prompt:     {prompt}\n  \
         Tools:      {tools}\n  Limits:     {}\n",
        definition.model(),
        definition.provider_name,
        provider.summary(),
        limits.join(" · "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_says_which_env_vars_each_provider_needs() {
        let found = configured(
            "[providers.direct]\npath = \"a.wasm\"\nmodel = \"m\"\nallowed_hosts = [\"a.com\"]\n\
             headers = { x = { value = \"${A_KEY}\", hosts = [\"a.com\"] } }\n\
             [providers.gateway]\npath = \"a.wasm\"\nallowed_hosts = [\"a.com\"]\n\
             base_url = \"http://gateway.internal/a\"\n\
             [tools.t]\npath = \"t.wasm\"\ndir = \"${HOME}/t\"\n\
             [agents.default]\nprovider = \"gateway\"\nmodel = \"n\"\n",
        )
        .unwrap();
        assert_eq!(found.providers[0].keys, ["A_KEY"]);
        // The gateway adds the key, so there's nothing to set.
        assert!(found.providers[1].keys.is_empty());
        assert_eq!(
            found.default_agent,
            Some(("gateway".into(), Some("n".into())))
        );
        assert_eq!(found.env_vars, ["A_KEY", "HOME"]);
        assert_eq!(configured("").unwrap(), Configured::default());
    }
}
