//! `zaun agents add`: add an agent definition to the config, with any tools
//! from the catalog it should get, after
//! showing everything it could reach and asking. What it reaches comes
//! from the config and the components it names, checked by the host as the
//! daemon would, never from what was asked for. Works without the daemon;
//! `zaun config reload` loads the agent.

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use host::install::printable;
use host::review::Review;

use crate::catalog::{self, Entry};
use crate::client::Client;
use crate::install::{
    Allow, Downloaded, approve, ask, check_allowed, env_users, insert_table, remind_env, render,
    replace,
};
use crate::oci::Reference;
use crate::reviewer::{Reviewer, Terminal};

pub struct Add {
    pub name: String,
    pub provider: String,
    pub model: Option<String>,
    pub tools: Vec<String>,
    pub system_prompt: Option<String>,
    pub include_date: bool,
    pub max_tokens: Option<u32>,
    pub max_model_calls: Option<u32>,
    /// Catalog entries to install and give it.
    pub install: Vec<Install>,
    /// Instead of the built-in one.
    pub catalog: Option<PathBuf>,
    /// Where installed components are kept.
    pub store: PathBuf,
    /// The daemon's, which no tool may be given.
    pub data_dir: PathBuf,
    /// For every tool being installed.
    pub allow: Allow,
    pub config: PathBuf,
}

/// A catalog entry to install.
#[derive(Clone)]
pub struct Install {
    pub entry: String,
    /// The tool's name in the config.
    pub name: String,
    /// Given to it instead of the directory it asks for.
    pub dir: Option<PathBuf>,
}

impl From<String> for Install {
    fn from(entry: String) -> Self {
        Self {
            name: entry.clone(),
            entry,
            dir: None,
        }
    }
}

pub async fn add(add: Add) -> Result<()> {
    // Before downloading what nobody could then approve.
    if !add.install.is_empty() && !add.allow.yes {
        check_terminal()?;
    }
    let reviewer = Terminal(|question: &str| {
        check_terminal()?;
        ask(question)
    });
    add_asking(add, None, reviewer).await?;
    Ok(())
}

/// The env vars the config `text` refers to that `daemon` doesn't have, all of
/// which it needs to load it. `None` if it can't say, as an older one can't.
pub(crate) async fn unset_env(daemon: &Client, text: &str) -> Option<Vec<String>> {
    let names = host::review::configured(text).ok()?.env_vars;
    daemon.unset_env(&names).await.ok()
}

/// `add`, asking `reviewer` unless `--yes` was given. Whether it was added.
/// With a `daemon` that uses this config, it warns about env vars that aren't
/// set there.
pub async fn add_asking(
    add: Add,
    daemon: Option<&Client>,
    mut reviewer: impl Reviewer,
) -> Result<bool> {
    let read_config = || {
        std::fs::read_to_string(&add.config)
            .with_context(|| format!("reading config {}", add.config.display()))
    };
    let config = add.config.display().to_string();
    let original = read_config()?;
    let entries = select(&add, &original).with_context(|| config.clone())?;
    let table = agent_table(&add)?;
    // Everything that can be checked before downloading anything.
    let mut known = table.clone();
    known.insert("tools", list(&add.tools));
    review(
        &insert(&original, &add.name, known).with_context(|| config.clone())?,
        &add.name,
        &config,
        &BTreeMap::new(),
    )
    .await?;

    // Downloaded before any question, so a failure costs no answers.
    let mut tools = Vec::new();
    for (install, entry) in add.install.iter().zip(entries) {
        let dir = install
            .dir
            .as_ref()
            .map(|dir| dir.to_str().context("the directory isn't UTF-8"));
        let from = Reference::parse(&entry.from)?;
        tools.push(
            Downloaded::get(
                &install.name,
                from,
                Some(&entry.sha256),
                None,
                &add.store,
                &add.data_dir,
                dir.transpose()?,
            )
            .await?,
        );
    }
    let grants: Vec<_> = tools.iter().flat_map(|tool| &tool.request.grants).collect();
    check_allowed(&grants, &add.allow)?;

    let mut text = original.clone();
    let mut added = String::new();
    let mut approved = Vec::new();
    let mut new = BTreeMap::new();
    for (install, tool) in add.install.iter().zip(&tools) {
        reviewer.show(&tool.describe("matches the catalog"));
        // With the tools before it, which may use the same secret.
        let users = env_users(&text)?;
        let mut answers = Answers {
            reviewer: &mut reviewer,
            // zaun picked this one itself, and the review shows it. With
            // nobody to ask, only what the flags allow.
            known: if install.dir.is_some() {
                Some(true)
            } else {
                add.allow.yes.then_some(false)
            },
        };
        let grants = approve(&tool.request.grants, &add.allow, &users, &mut answers)?;
        reviewer.show("\n");
        let table = tool.table(&grants)?;
        text = insert_table(&text, "tools", "tool", &tool.name, table.clone())?;
        added += &format!("{}\n", render(&tool.name, &table));
        approved.extend(grants);
        new.insert(tool.name.clone(), tool.bytes.clone());
    }
    text = insert(&text, &add.name, table.clone()).with_context(|| config.clone())?;
    let reviewed = review(&text, &add.name, &config, &new).await?;
    reviewer.show(&printable(&reviewed.text));
    // The review has it in full, quoted; as TOML its lines could pass for
    // other settings.
    let mut shown = table;
    let prompt = shown.remove("system_prompt").is_some();
    added += &printable(&insert("", &add.name, shown)?);
    reviewer.show(&format!(
        "\nTo be added to {config}{}:\n\n{added}\n",
        if prompt {
            ", with the prompt above"
        } else {
            ""
        }
    ));
    let unset = match daemon {
        Some(daemon) => unset_env(daemon, &text).await,
        None => None,
    };
    let missing = unset.as_deref().unwrap_or_default();
    if let Some(names) = not_set(missing) {
        reviewer.show(&format!(
            "  Warning: {names} where the daemon runs. Once this is added, the daemon can't load \
             the config, or start again, without {}.\n\n",
            if missing.len() == 1 { "it" } else { "them" }
        ));
    }
    if !add.allow.yes {
        let question = match &tools[..] {
            [] => format!("Add agent '{}'?", add.name),
            [tool] => format!("Add agent '{}' and tool '{}'?", add.name, tool.name),
            _ => format!("Add agent '{}' and {} tools?", add.name, tools.len()),
        };
        if !reviewer.ask(&question)? {
            reviewer.show("Not added.\n");
            return Ok(false);
        }
    }

    // Either may have been edited while the questions were open. A file that
    // changed isn't the one reviewed, even if it reaches the same things.
    if read_config()? != original || review(&text, &add.name, &config, &new).await? != reviewed {
        bail!("{config} or a component it uses changed in the meantime; nothing was added");
    }
    // The config last, so it never names a file that isn't there.
    for tool in &tools {
        tool.store()?;
    }
    replace(&add.config, &text)?;
    for tool in &tools {
        reviewer.show(&format!("Added [tools.{}] to {config}.\n", tool.name));
    }
    reviewer.show(&format!("Added [agents.{}] to {config}.", add.name));
    // Loading it would fail.
    if missing.is_empty() {
        reviewer.show(&format!(
            " Load it with `zaun config reload`, then try `zaun chat --agent {}`.",
            add.name
        ));
    }
    reviewer.show("\n");
    // Otherwise it's known which are missing.
    if unset.is_none() {
        reviewer.show(&remind_env(&approved));
    }
    Ok(true)
}

/// "A isn't set" or "A and B aren't set", if there are any.
pub(crate) fn not_set(names: &[String]) -> Option<String> {
    match names {
        [] => None,
        [name] => Some(format!("{name} isn't set")),
        [first @ .., last] => Some(format!("{} and {last} aren't set", first.join(", "))),
    }
}

/// A tool's questions, answered without asking if the answer is `known`.
struct Answers<'a, R> {
    reviewer: &'a mut R,
    known: Option<bool>,
}

impl<R: Reviewer> Reviewer for Answers<'_, R> {
    fn show(&mut self, text: &str) {
        self.reviewer.show(text);
    }
    fn ask(&mut self, question: &str) -> Result<bool> {
        match self.known {
            Some(answer) => Ok(answer),
            None => self.reviewer.ask(question),
        }
    }
}

async fn review(
    text: &str,
    name: &str,
    config: &str,
    new: &BTreeMap<String, Vec<u8>>,
) -> Result<Review> {
    host::review::agent_with(text, name, new)
        .await
        .map_err(|e| anyhow::anyhow!("{config} with this agent: {e}"))
}

pub(crate) fn check_terminal() -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("not a terminal, so nobody to ask; pass --yes to add it anyway");
    }
    Ok(())
}

/// The catalog's entry for each `--install`, once each tool is known to be
/// named once and to be new, or for `--tool`, to be there.
fn select(add: &Add, config: &str) -> Result<Vec<Entry>> {
    let mut seen = BTreeSet::new();
    for tool in add.tools.iter().chain(names(&add.install)) {
        if !seen.insert(tool) {
            bail!("tool '{tool}' is named more than once");
        }
    }
    let parsed: toml::Table = toml::from_str(config).context("parsing config")?;
    let configured = |tool: &str| {
        let tools = parsed.get("tools").and_then(|tools| tools.as_table());
        tools.is_some_and(|tools| tools.contains_key(tool))
    };
    let entries = if add.install.is_empty() && add.tools.iter().all(|tool| configured(tool)) {
        Vec::new()
    } else {
        catalog::load(add.catalog.as_deref())?
    };
    let has = |entries: &[Entry], tool: &str| entries.iter().any(|entry| entry.name == tool);
    for tool in &add.tools {
        if !configured(tool) && has(&entries, tool) {
            bail!("no tool named '{tool}'. The catalog has one: use --install {tool}");
        }
    }
    for tool in names(&add.install) {
        if configured(tool) {
            bail!(
                "it already has a tool named '{tool}'. To use that one: --tool {tool}. To install \
                 another beside it, use `zaun tools add` with a new name"
            );
        }
    }
    let mut entries: BTreeMap<_, _> = entries.into_iter().map(|e| (e.name.clone(), e)).collect();
    add.install
        .iter()
        .map(|Install { entry, .. }| {
            entries.remove(entry).with_context(|| {
                format!(
                    "the catalog has no tool named '{entry}'. Find one with `zaun tools search`"
                )
            })
        })
        .collect()
}

fn names(install: &[Install]) -> impl Iterator<Item = &String> {
    install.iter().map(|install| &install.name)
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
    let tools: Vec<_> = add
        .tools
        .iter()
        .chain(names(&add.install))
        .cloned()
        .collect();
    if !tools.is_empty() {
        table.insert("tools", list(&tools));
    }
    if add.include_date {
        table.insert("include_date", toml_edit::value(true));
    }
    if let Some(tokens) = add.max_tokens {
        table.insert("max_tokens", toml_edit::value(i64::from(tokens)));
    }
    if let Some(calls) = add.max_model_calls {
        table.insert("max_model_calls", toml_edit::value(i64::from(calls)));
    }
    if let Some(prompt) = &add.system_prompt {
        if prompt.trim().is_empty() {
            bail!("the system prompt is empty; leave it out to use the default");
        }
        table.insert("system_prompt", toml_edit::value(prompt));
    }
    Ok(table)
}

fn list(items: &[String]) -> toml_edit::Item {
    toml_edit::value(
        items
            .iter()
            .map(String::as_str)
            .collect::<toml_edit::Array>(),
    )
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
            system_prompt: None,
            include_date: false,
            max_tokens: None,
            max_model_calls: None,
            install: vec![],
            catalog: None,
            store: PathBuf::new(),
            data_dir: PathBuf::new(),
            allow: Allow::default(),
            config: PathBuf::new(),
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
            system_prompt: Some("  Keep notes.\nBe \"brief\".\n".into()),
            include_date: true,
            max_tokens: Some(100),
            max_model_calls: Some(5),
            ..options()
        };
        let config = "# mine\n[agents.default]\nprovider = \"p\" # keep\n";
        let text = insert(config, "notes", agent_table(&add).unwrap()).unwrap();
        assert!(text.starts_with(config), "{text}");
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let notes = &parsed["agents"]["notes"];
        assert_eq!(notes["model"].as_str(), Some("m"));
        assert_eq!(notes["tools"].as_array().unwrap().len(), 2);
        assert_eq!(
            notes["system_prompt"].as_str(),
            Some("  Keep notes.\nBe \"brief\".\n")
        );
        assert_eq!(notes["include_date"].as_bool(), Some(true));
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

    fn select_names(tools: &[&str], install: &[&str]) -> Result<Vec<String>> {
        let own = |name: &&str| name.to_string();
        let add = Add {
            tools: tools.iter().map(own).collect(),
            install: install.iter().map(own).map(Install::from).collect(),
            ..options()
        };
        let entries = select(&add, "[tools.files]\npath = \"mine.wasm\"\n")?;
        Ok(entries.into_iter().map(|entry| entry.name).collect())
    }

    #[test]
    fn catalog_tools_are_taken_in_the_order_given() {
        let names = select_names(&["files"], &["weather", "hacker-news"]).unwrap();
        assert_eq!(names, ["weather", "hacker-news"]);
        assert!(select_names(&["files"], &[]).unwrap().is_empty());
    }

    #[test]
    fn a_tool_must_be_named_once_and_with_the_right_flag() {
        for (tools, install, want) in [
            (&["files", "files"][..], &[][..], "more than once"),
            (&[], &["weather", "weather"], "more than once"),
            (&["weather"], &["weather"], "more than once"),
            (&[], &["files"], "--tool files"),
            (&["weather"], &[], "--install weather"),
            (&[], &["nope"], "no tool named 'nope'"),
        ] {
            let error = select_names(tools, install).unwrap_err().to_string();
            assert!(error.contains(want), "{tools:?} {install:?}: {error}");
        }
    }
}
