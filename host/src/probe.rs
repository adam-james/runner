//! Tries a provider before `zaun init` saves it: one real model request,
//! through the same sandbox a run gets, from a config that isn't saved yet.
use std::sync::Arc;
use std::time::Duration;

use wasmtime::{Error, Result, bail};

use super::*;

/// Long enough for a local model to be loaded from disk first.
const TIMEOUT: Duration = Duration::from_secs(120);
/// Room for a model that thinks before it replies.
const MAX_TOKENS: u32 = 1024;

/// A provider in a config.
#[derive(Clone, Debug, PartialEq)]
pub struct Provider {
    pub name: String,
    /// The component file.
    pub path: String,
    pub model: Option<String>,
    /// The env vars its table refers to, which the daemon needs set.
    pub env_vars: Vec<String>,
}

/// What a config has to choose from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Configured {
    pub providers: Vec<Provider>,
    /// The default agent's provider and the model it overrides that
    /// provider's with, if there is a default agent.
    pub default_agent: Option<(String, Option<String>)>,
    /// Every env var the whole config refers to.
    pub env_vars: Vec<String>,
}

/// Reads the providers in the config `text`, without its env vars or files.
pub fn configured(text: &str) -> Result<Configured> {
    let config = parse(text)?;
    let env_vars = |component: &ComponentConfig| -> Result<Vec<String>> {
        let mut names = Vec::new();
        let values = component.headers.values().map(|header| &header.value);
        for value in values.chain(&component.dir) {
            names.extend(install::env_vars(value)?);
        }
        names.sort();
        names.dedup();
        Ok(names)
    };
    let providers = config
        .providers
        .iter()
        .map(|(name, provider)| {
            Ok(Provider {
                name: name.clone(),
                path: provider.component.path.clone(),
                model: provider.model.clone(),
                env_vars: env_vars(&provider.component)
                    .map_err(|e| Error::msg(format!("[providers.{name}]: {e}")))?,
            })
        })
        .collect::<Result<_>>()?;
    let mut all = Vec::new();
    for (entry, component) in config_entries(&config) {
        all.extend(env_vars(component).map_err(|e| Error::msg(format!("{entry}: {e}")))?);
    }
    all.sort();
    all.dedup();
    Ok(Configured {
        providers,
        default_agent: config
            .agents
            .get(DEFAULT_AGENT)
            .map(|agent| (agent.provider.clone(), agent.model.clone())),
        env_vars: all,
    })
}

/// Asks `model` for a short reply through the provider `name` in the config
/// `text`, offering it a tool so one that can't use tools is refused. Reads
/// only that provider's env vars and component. Its errors are for the user,
/// with credentials redacted.
pub async fn check(text: &str, name: &str, model: &str) -> Result<()> {
    let mut config = parse(text)?;
    let Some(provider) = config.providers.remove(name) else {
        bail!("no provider named '{name}'");
    };
    config.providers = BTreeMap::from([(name.to_string(), provider)]);
    config.tools.clear();
    config.agents = BTreeMap::from([(
        DEFAULT_AGENT.to_string(),
        AgentConfig {
            provider: name.to_string(),
            model: Some(model.to_string()),
            tools: Vec::new(),
            system_prompt: None,
            include_date: false,
            max_tokens: Some(MAX_TOKENS),
            max_model_calls: Some(1),
        },
    )]);
    expand_config(&mut config)?;
    let runtime = Runtime::from_config(config).await?;
    let definition = &runtime.agents[DEFAULT_AGENT];
    let mut session = runtime.load_session(definition, Default::default()).await?;
    session.tool_definitions = vec![ToolDefinition {
        name: "current_time".into(),
        description: "Get the current time.".into(),
        input_schema_json: r#"{"type":"object","properties":{}}"#.into(),
    }];
    let request = ChatRequest {
        system: None,
        max_tokens: MAX_TOKENS,
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text("Reply with just: ok".into())],
        }],
    };
    let events: EventSink = Arc::new(|_| {});
    match tokio::time::timeout(TIMEOUT, session.chat(request, &events)).await {
        // Any reply will do, even one that's cut off or calls the tool.
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => bail!("{}", redact(&runtime.config, &describe(&error))),
        Err(_) => bail!("no reply after {} seconds", TIMEOUT.as_secs()),
    }
}

fn parse(text: &str) -> Result<ZaunConfig> {
    toml::from_str(text).map_err(|e| Error::msg(format!("parsing config: {e}")))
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
        assert_eq!(found.providers[0].env_vars, ["A_KEY"]);
        // The gateway adds the key, so there's nothing to set.
        assert!(found.providers[1].env_vars.is_empty());
        assert_eq!(
            found.default_agent,
            Some(("gateway".into(), Some("n".into())))
        );
        assert_eq!(found.env_vars, ["A_KEY", "HOME"]);
        assert_eq!(configured("").unwrap(), Configured::default());
    }
}
