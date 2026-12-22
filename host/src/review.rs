//! What an agent definition could reach, for `runner agents add` to show
//! before the definition is saved: its provider and tools, the host tools
//! it gets, and every agent it can delegate to, from the config and its
//! components' imports. Like `inspect`, for people to read, never for
//! enforcement.

use std::collections::{BTreeMap, BTreeSet};

use wasmtime::{Error, Result};

use crate::inspect::{Capabilities, ComponentKind};
use crate::{AgentDefinition, ComponentConfig, RunnerConfig};

/// The most of a system prompt shown, in characters.
const MAX_PROMPT: usize = 200;

/// Checks the config `text` as the daemon would, without its env vars or
/// compiling anything, and describes what `agent` could reach. Component
/// files are read, and must match their pinned SHA-256.
pub async fn agent(text: &str, agent: &str) -> Result<String> {
    let config: RunnerConfig =
        toml::from_str(text).map_err(|e| Error::msg(format!("parsing config: {e}")))?;
    let agents = crate::resolve_agents(&config)?;
    if !agents.contains_key(agent) {
        return Err(Error::msg(format!("no agent named '{agent}'")));
    }
    // It, then each agent it can start, directly or through another.
    let mut reached = vec![agent.to_string()];
    let mut next = 0;
    while next < reached.len() {
        for target in &agents[&reached[next]].delegates {
            if !reached.contains(target) {
                reached.push(target.clone());
            }
        }
        next += 1;
    }
    let mut components = Components::new();
    for name in &reached {
        let definition = &agents[name];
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
        for (kind, name, component) in needed {
            let key = (kind == ComponentKind::Tool, name.clone());
            if let std::collections::btree_map::Entry::Vacant(entry) = components.entry(key) {
                entry.insert(capabilities(kind, name, component).await?);
            }
        }
    }
    let mut out = describe(agent, &agents[agent], &components);
    if reached.len() > 1 {
        out += "\nIt can start these agents, which reach:\n";
        for name in &reached[1..] {
            out += "\n";
            out += &describe(name, &agents[name], &components);
        }
    }

    // Everything at once, since a delegate's reach is the agent's too.
    let all: Vec<&Capabilities> = components.values().collect();
    let hosts: BTreeSet<_> = all
        .iter()
        .filter(|caps| caps.has_network())
        .flat_map(|caps| &caps.allowed_hosts)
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
        "\nIn all{}:\n  Network: {}\n  Headers: {}\n  Files:   {}\n",
        if reached.len() > 1 {
            ", counting delegation"
        } else {
            ""
        },
        list(hosts.into_iter().cloned().collect()),
        list(headers.into_iter().collect()),
        list(files.into_iter().collect()),
    );
    if reached
        .iter()
        .any(|name| agents[name].inspect_components || agents[name].read_audit_trails)
    {
        out += "  Host:    reads data the host keeps; see host tools above\n";
    }
    Ok(out)
}

async fn capabilities(
    kind: ComponentKind,
    name: &str,
    component: &ComponentConfig,
) -> Result<Capabilities> {
    let path = component.path.clone();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(path))
        .await
        .map_err(|e| Error::msg(e.to_string()))?
        .map_err(|e| Error::msg(format!("reading {kind} {name} ({}): {e}", component.path)))?;
    crate::check_sha256(component, &crate::audit::digest(&bytes))?;
    let imports = crate::wat::imports(&bytes)
        .map_err(|e| Error::msg(format!("{kind} {name} ({}): {e}", component.path)))?;
    Ok(Capabilities::from_imports(imports, kind, name, component))
}

/// Components' capabilities by whether they're a tool, and name.
type Components = BTreeMap<(bool, String), Capabilities>;

/// One agent's own reach, a field per line.
fn describe(name: &str, definition: &AgentDefinition, components: &Components) -> String {
    let provider = &components[&(false, definition.provider_name.clone())];
    let prompt = match &definition.system_prompt {
        None => format!("the default, {:?}", crate::DEFAULT_SYSTEM_PROMPT),
        Some(text) => {
            // On one line, so it can't pass for the lines below it.
            let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut short: String = words.chars().take(MAX_PROMPT).collect();
            if short.len() < words.len() {
                short.push('…');
            }
            format!("{short:?}")
        }
    };
    let tools = if definition.tools.is_empty() {
        "none".to_string()
    } else {
        definition
            .tools
            .keys()
            .map(|name| format!("{name}: {}", components[&(true, name.clone())].summary()))
            .collect::<Vec<_>>()
            .join("\n             ")
    };
    let mut host = Vec::new();
    if !definition.delegates.is_empty() {
        host.push(format!(
            "delegate, wait: start runs of {} and wait for them",
            definition.delegates.join(", ")
        ));
    }
    if definition.inspect_components {
        host.push(format!(
            "{}: reads every configured component's imports, exports and config",
            crate::wat::TOOL
        ));
    }
    if definition.read_audit_trails {
        host.push(format!(
            "{}: reads other runs' and sessions' audit records",
            crate::trails::TOOL
        ));
    }
    let host = if host.is_empty() {
        "none".to_string()
    } else {
        host.join("\n             ")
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
         Tools:      {tools}\n  Host tools: {host}\n  Limits:     {}\n",
        definition.model(),
        definition.provider_name,
        provider.summary(),
        limits.join(" · "),
    )
}
