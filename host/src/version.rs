//! Agent versions: what an agent definition allowed, kept so an audit trail
//! can be checked against it after `zaun.toml` has changed.
//!
//! A version is a snapshot of the resolved definition: its provider and
//! model, every tool's capabilities and component digest, its
//! limits, and a hash of its system prompt. Its id is the
//! snapshot's SHA-256, so the same definition always has the same id and any
//! change, to the config or a component's bytes, makes a new one.
//!
//! Like audit records, a snapshot never holds a credential: headers appear
//! by name and the hosts they go to (`inspect::HeaderGrant`), and the system
//! prompt only as a hash.
use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use crate::AgentInfo;
use crate::inspect::Capabilities;

/// Bumped whenever a snapshot field changes meaning or goes away. Part of
/// the snapshot, so a bump makes every version new.
pub const SCHEMA_VERSION: u32 = 1;

/// An agent definition's version: its id and the snapshot it hashes.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentVersion {
    /// `sha256:<hex>` of `definition`'s JSON.
    pub id: String,
    pub definition: Value,
    /// The releases its components were installed from. Only labels, so not
    /// part of what `id` hashes.
    pub sources: Sources,
}

/// The release each component of an agent was installed from, e.g.
/// `ghcr.io/owner/tool:1.0.0`, by its config table, e.g. `tools.search`.
/// Leaves out those the config names no release for.
pub type Sources = BTreeMap<String, String>;

/// A provider or tool as configured, and the component file it loaded.
#[derive(Serialize)]
pub(crate) struct ComponentSnapshot<'a> {
    pub digest: Option<&'a str>,
    #[serde(flatten)]
    pub capabilities: &'a Capabilities,
}

#[derive(Serialize)]
pub(crate) struct Snapshot<'a> {
    pub schema: u32,
    pub agent: &'a str,
    pub model: &'a str,
    pub provider: ComponentSnapshot<'a>,
    /// By name.
    pub tools: Vec<ComponentSnapshot<'a>>,
    /// This and `delegates` are always empty. Agents could once have tools
    /// built into the host and start runs of others; dropping the fields
    /// would make every version new and pause every schedule.
    pub host_tools: [&'a str; 0],
    pub delegates: [&'a str; 0],
    pub max_tokens: u32,
    pub max_model_calls: Option<u32>,
    /// SHA-256 of the system prompt it runs with, the default if it sets none.
    pub system_prompt_sha256: String,
    /// Left out when off, so versions from before it existed stay the same.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub include_date: bool,
}

impl Snapshot<'_> {
    pub(crate) fn version(&self) -> AgentVersion {
        let definition = serde_json::to_value(self).expect("snapshot is serializable");
        AgentVersion {
            id: crate::audit::digest(definition.to_string().as_bytes()),
            definition,
            sources: Sources::new(),
        }
    }
}

/// What a schedule's runs were approved to use: its agent's version, by
/// agent name. Pins from when agents could start runs of others may name
/// more, and no longer match.
pub type Pin = BTreeMap<String, String>;

/// `agent`'s pin under the definitions in `agents`, or `None` if it isn't
/// one of them.
pub fn pin(agents: &[AgentInfo], agent: &str) -> Option<Pin> {
    let info = agents.iter().find(|info| info.name == agent)?;
    Some(Pin::from([(agent.to_string(), info.version.clone())]))
}

/// The agents whose version in `current` isn't the one in `pinned`,
/// sorted. All of `pinned`'s if `current` is `None`, i.e. the agent
/// is gone from the config.
pub fn changed(pinned: &Pin, current: Option<&Pin>) -> Vec<String> {
    let empty = Pin::new();
    let current = current.unwrap_or(&empty);
    let mut changed: Vec<String> = pinned
        .keys()
        .chain(current.keys())
        .filter(|agent| pinned.get(*agent) != current.get(*agent))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_names_the_agents_version() {
        let agents = [("reader", "v1"), ("writer", "v2")].map(|(name, version)| AgentInfo {
            name: name.into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            tools: vec![],
            max_tokens: 1,
            max_model_calls: None,
            version: version.into(),
            tool_access: Default::default(),
        });
        assert_eq!(
            pin(&agents, "reader"),
            Some(Pin::from([("reader".into(), "v1".into())]))
        );
        assert_eq!(pin(&agents, "missing"), None);
    }

    #[test]
    fn changes_name_every_agent_whose_version_differs() {
        let pinned: Pin = [("a", "v1"), ("b", "v2")]
            .map(|(a, v)| (a.to_string(), v.to_string()))
            .into();
        assert!(changed(&pinned, Some(&pinned)).is_empty());
        let mut current = pinned.clone();
        current.insert("b".into(), "v3".into());
        current.insert("c".into(), "v4".into());
        assert_eq!(changed(&pinned, Some(&current)), ["b", "c"]);
        assert_eq!(changed(&pinned, None), ["a", "b"]);
    }
}
