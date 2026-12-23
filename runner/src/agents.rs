//! `runner agents add`: add an agent definition to the config, after
//! showing everything it could reach and asking. What it reaches comes
//! from the config and the components it names, checked by the host as the
//! daemon would, never from what was asked for. Works without the daemon;
//! `runner config reload` loads the agent.

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use host::install::printable;

use crate::install::{ask, color, highlight, insert_table};

pub struct Add {
    pub name: String,
    pub provider: String,
    pub model: Option<String>,
    pub tools: Vec<String>,
    pub delegates: Vec<String>,
    pub system_prompt: Option<String>,
    pub include_date: bool,
    pub max_tokens: Option<u32>,
    pub max_model_calls: Option<u32>,
    pub inspect_components: bool,
    pub read_audit_trails: bool,
    pub search_tools: bool,
    pub config: PathBuf,
    pub yes: bool,
}

pub async fn add(add: Add) -> Result<()> {
    let read_config = || {
        std::fs::read_to_string(&add.config)
            .with_context(|| format!("reading config {}", add.config.display()))
    };
    let config = add.config.display().to_string();
    let table = agent_table(&add)?;
    let text = insert(&read_config()?, &add.name, table.clone()).with_context(|| config.clone())?;
    let review = host::review::agent(&text, &add.name)
        .await
        .map_err(|e| anyhow::anyhow!("{config} with this agent: {e}"))?;
    print!("{}", highlight(&printable(&review), color()));
    println!(
        "\nTo be added to {config}:\n\n{}",
        printable(&insert("", &add.name, table.clone())?)
    );
    if !add.yes {
        if !std::io::stdin().is_terminal() {
            bail!("not a terminal, so nobody to ask; pass --yes to add it anyway");
        }
        if !ask(&format!("Add agent '{}'?", add.name))? {
            println!("Not added.");
            return Ok(());
        }
    }

    // Read again: it may have been edited while the question was open. What
    // was reviewed still holds, as the rest of the config is checked again.
    let text = insert(&read_config()?, &add.name, table).with_context(|| config.clone())?;
    host::review::agent(&text, &add.name)
        .await
        .map_err(|e| anyhow::anyhow!("{config} changed, and with this agent: {e}"))?;
    std::fs::write(&add.config, text).with_context(|| format!("writing config {config}"))?;
    println!(
        "Added [agents.{}] to {config}. Load it with `runner config reload`, then try `runner \
         chat --agent {}`.",
        add.name, add.name,
    );
    Ok(())
}

fn insert(text: &str, name: &str, table: toml_edit::Table) -> Result<String> {
    insert_table(text, "agents", "agent", name, table)
}

/// The `[agents.<name>]` table: only what was given, so the rest keeps its
/// defaults, and the prompt last since it's usually long.
fn agent_table(add: &Add) -> Result<toml_edit::Table> {
    let mut table = toml_edit::Table::new();
    table.insert("provider", toml_edit::value(&add.provider));
    if let Some(model) = &add.model {
        table.insert("model", toml_edit::value(model));
    }
    let list = |items: &[String]| {
        toml_edit::value(
            items
                .iter()
                .map(String::as_str)
                .collect::<toml_edit::Array>(),
        )
    };
    if !add.tools.is_empty() {
        table.insert("tools", list(&add.tools));
    }
    if !add.delegates.is_empty() {
        table.insert("delegates", list(&add.delegates));
    }
    for (key, set) in [
        ("inspect_components", add.inspect_components),
        ("read_audit_trails", add.read_audit_trails),
        ("search_tools", add.search_tools),
        ("include_date", add.include_date),
    ] {
        if set {
            table.insert(key, toml_edit::value(true));
        }
    }
    if let Some(tokens) = add.max_tokens {
        table.insert("max_tokens", toml_edit::value(i64::from(tokens)));
    }
    if let Some(calls) = add.max_model_calls {
        table.insert("max_model_calls", toml_edit::value(i64::from(calls)));
    }
    if let Some(prompt) = &add.system_prompt {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            bail!("the system prompt is empty; leave it out to use the default");
        }
        table.insert("system_prompt", toml_edit::value(prompt));
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Add {
        Add {
            name: "notes".into(),
            provider: "p".into(),
            model: None,
            tools: vec![],
            delegates: vec![],
            system_prompt: None,
            include_date: false,
            max_tokens: None,
            max_model_calls: None,
            inspect_components: false,
            read_audit_trails: false,
            search_tools: false,
            config: PathBuf::new(),
            yes: false,
        }
    }

    #[test]
    fn only_what_was_given_is_written() {
        let table = agent_table(&options()).unwrap();
        assert_eq!(
            insert("", "notes", table).unwrap(),
            "[agents.notes]\nprovider = \"p\"\n"
        );
    }

    #[test]
    fn the_table_reads_back_as_given() {
        let add = Add {
            model: Some("m".into()),
            tools: vec!["a".into(), "b".into()],
            delegates: vec!["helper".into()],
            system_prompt: Some("  Keep notes.\nBe \"brief\".\n".into()),
            include_date: true,
            max_tokens: Some(100),
            max_model_calls: Some(5),
            read_audit_trails: true,
            search_tools: true,
            ..options()
        };
        let config = "# mine\n[agents.default]\nprovider = \"p\" # keep\n";
        let text = insert(config, "notes", agent_table(&add).unwrap()).unwrap();
        assert!(text.starts_with(config), "{text}");
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let notes = &parsed["agents"]["notes"];
        assert_eq!(notes["model"].as_str(), Some("m"));
        assert_eq!(notes["tools"].as_array().unwrap().len(), 2);
        assert_eq!(notes["delegates"][0].as_str(), Some("helper"));
        assert_eq!(
            notes["system_prompt"].as_str(),
            Some("Keep notes.\nBe \"brief\".")
        );
        assert_eq!(notes["include_date"].as_bool(), Some(true));
        assert_eq!(notes["read_audit_trails"].as_bool(), Some(true));
        assert_eq!(notes["search_tools"].as_bool(), Some(true));
        assert!(notes.get("inspect_components").is_none());
        assert_eq!(notes["max_model_calls"].as_integer(), Some(5));
        assert!(insert(&text, "notes", agent_table(&add).unwrap()).is_err());
    }

    #[test]
    fn an_empty_prompt_is_refused() {
        let add = Add {
            system_prompt: Some(" \n".into()),
            ..options()
        };
        assert!(agent_table(&add).is_err());
    }
}
