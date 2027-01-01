//! `propose_changes`: how the builder agent proposes a new agent. It reaches
//! nothing and changes nothing. It checks the proposal's shape, so the model
//! can fix a bad one right away; `zaun chat` reads the call's input, checks it
//! against the config and asks the person.

wit_bindgen::generate!({
    world: "tool-guest",
    path: "../../wit",
});

use exports::local::agent::tool_api::{Guest, ToolDescription};

struct ProposeChanges;

const MAX_PROMPT_BYTES: usize = 20_000;

/// `zaun chat` reads the same fields from the call's input.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    name: String,
    provider: String,
    model: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    install: Vec<String>,
    system_prompt: Option<String>,
}

impl Guest for ProposeChanges {
    fn describe() -> ToolDescription {
        ToolDescription {
            name: "propose_changes".to_string(),
            description: "Propose a new zaun agent. This changes nothing: once your turn ends, \
                          the person sees what the agent could reach and decides whether to add \
                          it. Call it once for each agent."
                .to_string(),
            input_schema_json: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The agent's name: 1 to 64 letters, digits, hyphens or \
                                        underscores, and not one that's taken",
                    },
                    "provider": {
                        "type": "string",
                        "description": "The name of a configured provider",
                    },
                    "model": {
                        "type": "string",
                        "description": "Only to use another model than the provider's own",
                    },
                    "tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Installed tools to give it, by name",
                    },
                    "install": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Catalog tools to install and give it, by name",
                    },
                    "system_prompt": {
                        "type": "string",
                        "description": "The agent's instructions",
                    },
                },
                "required": ["name", "provider"],
                "additionalProperties": false,
            })
            .to_string(),
        }
    }

    fn call(input_json: String) -> Result<String, String> {
        check(&input_json)
    }
}

fn check(input_json: &str) -> Result<String, String> {
    let proposal: Proposal = serde_json::from_str(input_json).map_err(|e| e.to_string())?;
    let name = &proposal.name;
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err("'name' must be 1 to 64 letters, digits, hyphens or underscores".into());
    }
    if proposal.provider.trim().is_empty() {
        return Err("'provider' is empty".into());
    }
    if proposal.model.is_some_and(|model| model.trim().is_empty()) {
        return Err("'model' is empty; leave it out to use the provider's own".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for tool in proposal.tools.iter().chain(&proposal.install) {
        if tool.trim().is_empty() {
            return Err("a tool's name is empty".into());
        }
        if !seen.insert(tool) {
            return Err(format!("tool {tool:?} is listed more than once"));
        }
    }
    if let Some(prompt) = &proposal.system_prompt {
        if prompt.trim().is_empty() {
            return Err("'system_prompt' is empty; leave it out to use the default".into());
        }
        if prompt.len() > MAX_PROMPT_BYTES {
            return Err(format!(
                "'system_prompt' is longer than {MAX_PROMPT_BYTES} bytes"
            ));
        }
    }
    Ok(format!(
        "Proposed agent '{name}'. It hasn't been added: the person is asked once your turn ends."
    ))
}

export!(ProposeChanges);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proposal_is_accepted_without_claiming_it_was_added() {
        for input in [
            r#"{"name": "briefing", "provider": "anthropic", "tools": ["web_search"],
                "install": ["weather", "hacker-news"], "system_prompt": "Be brief."}"#,
            r#"{"name": "plain", "provider": "anthropic"}"#,
        ] {
            assert!(check(input).unwrap().contains("hasn't been added"));
        }
    }

    #[test]
    fn a_bad_shape_says_what_to_fix() {
        for (input, want) in [
            ("{}", "name"),
            (
                r#"{"name": "a", "provider": "p", "allowed_hosts": []}"#,
                "allowed_hosts",
            ),
            (r#"{"name": "a b", "provider": "p"}"#, "'name'"),
            (r#"{"name": "a", "provider": " "}"#, "'provider'"),
            (r#"{"name": "a", "provider": "p", "model": ""}"#, "'model'"),
            (
                r#"{"name": "a", "provider": "p", "tools": "weather"}"#,
                "sequence",
            ),
            (
                r#"{"name": "a", "provider": "p", "tools": ["x"], "install": ["x"]}"#,
                "more than once",
            ),
            (
                r#"{"name": "a", "provider": "p", "system_prompt": "\n"}"#,
                "'system_prompt'",
            ),
        ] {
            let error = check(input).unwrap_err();
            assert!(error.contains(want), "{input}: {error}");
        }
    }
}
