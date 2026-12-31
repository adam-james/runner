//! `zaun init`: set up a provider and check that it works before saving it.
//! Runs locally, needing no model or daemon. It never asks for a key, only
//! names the env var the config refers to. Nothing is saved until the
//! provider has answered and the change has been shown and agreed to.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use host::install::printable;
use host::probe::{Configured, Provider, configured};
use toml_edit::{DocumentMut, Item, Table};

use crate::install::{insert_table, replace};

/// Where the built-in providers' settings come from.
const EXAMPLES: &str = include_str!("../../zaun.full.example.toml");
/// What `./build.sh` starts `zaun.toml` from.
const BASE: &str = include_str!("../../zaun.example.toml");
const KINDS: [(&str, &str); 3] = [
    ("Anthropic", "anthropic"),
    ("OpenAI", "openai"),
    ("Ollama (local, no API key)", "ollama"),
];
const HEADER: &str = "# Written by `zaun init`. Find tools with `zaun tools search`, and add more\n\
                      # agents with `zaun agents add`. See docs/configuration.md.\n\n";

/// Asks a question, with the answer that Enter gives. `None` once there's
/// nobody left to answer.
type Ask<'a> = dyn FnMut(&str, &str) -> Result<Option<String>> + 'a;

pub struct Init {
    pub config: PathBuf,
    /// Where the providers were built.
    pub target: PathBuf,
}

/// Where cargo builds, as `build.sh` does.
pub fn default_target() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| "target".into(), PathBuf::from)
}

pub async fn init(init: Init) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("not a terminal, so nobody to ask");
    }
    init_asking(
        init,
        &mut ask,
        |name| std::env::var_os(name).is_some_and(|value| !value.is_empty()),
        async |text, name, model| {
            host::probe::check(text, name, model)
                .await
                .map_err(|e| anyhow::anyhow!("{e:#}"))
        },
    )
    .await
}

fn ask(question: &str, default: &str) -> Result<Option<String>> {
    if default.is_empty() {
        print!("{question} ");
    } else {
        print!("{question} [{default}] ");
    }
    std::io::stdout().flush()?;
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer)? == 0 {
        println!();
        return Ok(None);
    }
    let answer = answer.trim();
    Ok(Some(
        if answer.is_empty() { default } else { answer }.into(),
    ))
}

/// `init`, asking with `ask`. `is_set` says whether an env var has a value,
/// and `check` tries a provider and model in a config.
pub async fn init_asking(
    init: Init,
    ask: &mut Ask<'_>,
    is_set: impl Fn(&str) -> bool,
    check: impl AsyncFn(&str, &str, &str) -> Result<()>,
) -> Result<()> {
    let path = init.config;
    let shown = printable(&path.display().to_string());
    let read = || match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading config {shown}")),
    };
    let original = read()?;
    // Nobody has made the example theirs, and leaving its provider in would
    // keep the daemon from starting without that provider's key.
    let example = original.as_deref() == Some(BASE);
    let text = match &original {
        Some(text) if !example => text.clone(),
        _ => String::new(),
    };
    let found = configured(&text).map_err(|e| anyhow::anyhow!("{shown}: {e}"))?;
    if example {
        println!("{shown} is still the example that build.sh made, so this starts it afresh.\n");
    }

    let Some(choice) = choose(&found, &shown, &init.target, ask)? else {
        return stopped();
    };
    let (name, table) = match choice {
        Choice::Existing(name) => (name, None),
        Choice::New(name, table) => (name, Some(table)),
    };
    let is_new = table.is_some();
    let mut new = match table {
        Some(table) => insert_table(&text, "providers", "provider", &name, table)?,
        None => text.clone(),
    };
    let adds_agent = found.default_agent.is_none();
    if adds_agent {
        let mut agent = Table::new();
        agent.insert("provider", toml_edit::value(&name));
        new = insert_table(&new, "agents", "agent", host::DEFAULT_AGENT, agent)?;
    }
    let provider = provider(&new, &name)?;

    if !Path::new(&provider.path).is_file() {
        bail!(
            "there's no component at {}. Providers are built from source for now: run \
             ./build.sh in zaun's repository, and run `zaun init` from there. No changes saved.",
            printable(&provider.path)
        );
    }
    let missing: Vec<_> = provider.env_vars.iter().filter(|v| !is_set(v)).collect();
    if !missing.is_empty() {
        let names: Vec<_> = missing.iter().map(|name| name.as_str()).collect();
        bail!(
            "provider '{name}' needs {}, which {} set. Set {} in your shell and run `zaun init` \
             again. No changes saved.",
            names.join(" and "),
            if names.len() == 1 { "isn't" } else { "aren't" },
            if names.len() == 1 { "it" } else { "them" },
        );
    }

    // Such as for a name that can't be one, before asking more.
    if is_new {
        review(&new, &shown).await?;
    }

    // What runs would use: the default agent may override the provider's.
    let mut model = match &found.default_agent {
        Some((of, Some(model))) if *of == name => Some(model.clone()),
        _ => provider.model.clone(),
    };
    // Otherwise an agent uses the one in the config, so trying another would
    // say nothing about what it runs with.
    let asked = is_new || model.is_none();
    if asked {
        let Some(answer) = ask("Model?", model.as_deref().unwrap_or_default())? else {
            return stopped();
        };
        model = Some(answer);
    }
    let mut model = model.unwrap_or_default();
    loop {
        if model.is_empty() {
            println!("A model is needed.");
        } else {
            println!("Asking {} for a short reply...", printable(&model));
            match check(&new, &name, &model).await {
                Ok(()) => break,
                Err(error) => println!(
                    "That didn't work: {}\n",
                    printable(&error.to_string()).trim_end()
                ),
            }
        }
        let question = if asked {
            "Try again, use another model, or stop? (t/m/s)"
        } else {
            "Try again, or stop? (t/s)"
        };
        match ask(question, "s")?.as_deref() {
            Some("t") => {}
            Some("m") if asked => match ask("Model?", "")? {
                Some(answer) => model = answer,
                None => return stopped(),
            },
            _ => return stopped(),
        }
    }
    println!("It works.\n");

    // A provider without a model keeps it that way; the agent says which.
    if is_new {
        new = with_model(&new, "providers", &name, &model)?;
    } else if adds_agent && provider.model.is_none() {
        new = with_model(&new, "agents", host::DEFAULT_AGENT, &model)?;
    }
    let same = |a: &str, b: &str| configured(a).ok() == configured(b).ok();
    if new == text || (example && same(&new, BASE)) {
        if asked && !example {
            // The provider has no model, and what uses it isn't changed here.
            println!(
                "Nothing to save. Provider {name} has no model of its own, so give each agent \
                 that uses it one, or set it in [providers.{name}]: model = {}",
                toml_edit::Value::from(model.as_str())
            );
        } else {
            println!("{shown} already has it, so there's nothing to save.");
        }
        return next(&shown, &new, &name, &is_set);
    }
    // As the daemon will read it.
    review(&new, &shown).await?;

    let mut added = String::new();
    if is_new {
        added = copy(&new, &added, "providers", &name)?;
    }
    if adds_agent {
        added = copy(&new, &added, "agents", host::DEFAULT_AGENT)?;
    }
    let action = match (&original, example) {
        (_, true) => "Replaces the example in",
        (None, _) => "To be saved as",
        _ => "To be added to",
    };
    println!("{action} {shown}:\n\n{}", printable(added.trim_start()));
    let answer = ask(&format!("Save {shown}? [y/N]"), "")?;
    if !answer.is_some_and(|a| matches!(a.to_ascii_lowercase().as_str(), "y" | "yes")) {
        return stopped();
    }
    if read()? != original {
        bail!("{shown} changed in the meantime; run `zaun init` again. No changes saved.");
    }
    if text.is_empty() {
        new = format!("{HEADER}{new}");
    }
    replace(&path, &new)?;
    println!("Saved.");
    if let Some((of, _)) = &found.default_agent
        && *of != name
    {
        println!(
            "The default agent still uses {of}. For an agent that uses this one: \
             `zaun agents add NAME --provider {name}`."
        );
    }
    next(&shown, &new, &name, &is_set)
}

/// Checks the changed config `text` as the daemon would.
async fn review(text: &str, shown: &str) -> Result<()> {
    host::review::agent(text, host::DEFAULT_AGENT)
        .await
        .map_err(|e| anyhow::anyhow!("{shown} with this change: {e}. No changes saved."))?;
    Ok(())
}

enum Choice {
    Existing(String),
    New(String, Table),
}

/// A provider that's there, the default agent's first, or a new one.
fn choose(
    found: &Configured,
    shown: &str,
    target: &Path,
    ask: &mut Ask<'_>,
) -> Result<Option<Choice>> {
    if !found.providers.is_empty() {
        let default = found.default_agent.as_ref().map(|(name, _)| name);
        let mut providers: Vec<_> = found.providers.iter().collect();
        providers.sort_by_key(|provider| Some(&provider.name) != default);
        println!("{shown} has these providers:");
        for (i, provider) in providers.iter().enumerate() {
            println!(
                "  {}. {}{}{}",
                i + 1,
                printable(&provider.name),
                provider
                    .model
                    .as_ref()
                    .map(|model| format!(" ({})", printable(model)))
                    .unwrap_or_default(),
                if Some(&provider.name) == default {
                    ", which the default agent uses"
                } else {
                    ""
                },
            );
        }
        println!("  {}. Add another", providers.len() + 1);
        let Some(i) = pick("Check one, or add another?", providers.len() + 1, ask)? else {
            return Ok(None);
        };
        if let Some(provider) = providers.get(i) {
            return Ok(Some(Choice::Existing(provider.name.clone())));
        }
        println!();
    }
    println!("Providers:");
    for (i, (label, _)) in KINDS.iter().enumerate() {
        println!("  {}. {label}", i + 1);
    }
    let Some(i) = pick("Which one?", KINDS.len(), ask)? else {
        return Ok(None);
    };
    let kind = KINDS[i].1;
    let taken = |name: &str| found.providers.iter().any(|p| p.name == name);
    let mut name = kind.to_string();
    while taken(&name) {
        let free = (2..)
            .map(|n| format!("{kind}-{n}"))
            .find(|name| !taken(name))
            .expect("there's always another number");
        println!("There's already a provider named {name}, which stays as it is.");
        match ask("Name for the new one?", &free)? {
            Some(answer) => name = answer,
            None => return Ok(None),
        }
    }
    Ok(Some(Choice::New(name, example_table(kind, target)?)))
}

/// The number picked, from 0; asks again if it isn't one of them.
fn pick(question: &str, count: usize, ask: &mut Ask<'_>) -> Result<Option<usize>> {
    loop {
        let Some(answer) = ask(question, "1")? else {
            return Ok(None);
        };
        match answer.parse::<usize>() {
            Ok(n) if (1..=count).contains(&n) => return Ok(Some(n - 1)),
            _ => println!("Type a number from 1 to {count}."),
        }
    }
}

fn stopped() -> Result<()> {
    println!("Stopped. No changes saved.");
    Ok(())
}

/// What to do once the config is as it should be.
fn next(shown: &str, text: &str, name: &str, is_set: &impl Fn(&str) -> bool) -> Result<()> {
    let found = configured(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let needed = provider(text, name)?.env_vars;
    if !needed.is_empty() {
        println!(
            "The daemon reads {} when it starts, so set it there too.",
            needed.join(" and ")
        );
    }
    // The daemon needs every one that the config names, used or not.
    let others: Vec<_> = found
        .env_vars
        .into_iter()
        .filter(|name| !needed.contains(name) && !is_set(name))
        .collect();
    if !others.is_empty() {
        println!(
            "It won't start without {} either, which other parts of {shown} use.",
            others.join(" and ")
        );
    }
    println!(
        "\nStart the daemon:  zaun serve --config {shown}\nThen chat:         zaun chat\n\n\
         If it's already running, `zaun config reload` loads the change. A new or changed \
         variable needs a restart."
    );
    Ok(())
}

fn provider(text: &str, name: &str) -> Result<Provider> {
    configured(text)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .providers
        .into_iter()
        .find(|provider| provider.name == name)
        .with_context(|| format!("no provider named '{name}'"))
}

/// A built-in provider's table, pointing at where it's built.
fn example_table(kind: &str, target: &Path) -> Result<Table> {
    let examples: DocumentMut = EXAMPLES.parse().context("parsing the built-in examples")?;
    let mut table = examples["providers"][kind]
        .as_table()
        .with_context(|| format!("no example for provider {kind}"))?
        .clone();
    // Without the comment above it or its place in that file.
    table.decor_mut().clear();
    table.set_position(None);
    let path = target.join(format!("wasm32-wasip2/release/{kind}.wasm"));
    let path = path.to_str().context("the build folder isn't UTF-8")?;
    table["path"] = toml_edit::value(path);
    Ok(table)
}

fn with_model(text: &str, section: &str, name: &str, model: &str) -> Result<String> {
    let mut config: DocumentMut = text.parse().context("parsing config")?;
    config[section][name]["model"] = toml_edit::value(model);
    Ok(config.to_string())
}

/// `to` with `text`'s `[<section>.<name>]` added, to show what's new.
fn copy(text: &str, to: &str, section: &str, name: &str) -> Result<String> {
    let config: DocumentMut = text.parse().context("parsing config")?;
    let Item::Table(table) = &config[section][name] else {
        bail!("[{section}.{name}] isn't a table");
    };
    let mut table = table.clone();
    table.set_position(None);
    insert_table(to, section, section, name, table)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// A config folder with built components, and what `init` was told.
    struct Setup {
        dir: tempfile::TempDir,
        set: Vec<&'static str>,
        /// What the provider says to each check; it works once they run out.
        failures: Vec<&'static str>,
    }

    struct Outcome {
        result: Result<()>,
        config: Option<String>,
        asked: Vec<String>,
        /// The provider and model of each check.
        checked: Vec<(String, String)>,
    }

    impl Setup {
        fn new(set: &[&'static str]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let built = dir.path().join("built/wasm32-wasip2/release");
            std::fs::create_dir_all(&built).unwrap();
            for (_, kind) in KINDS {
                // The smallest component.
                std::fs::write(built.join(format!("{kind}.wasm")), b"\0asm\x0d\0\x01\0").unwrap();
            }
            Self {
                dir,
                set: set.to_vec(),
                failures: Vec::new(),
            }
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join("zaun.toml")
        }

        fn target(&self) -> PathBuf {
            self.dir.path().join("built")
        }

        fn write(&self, text: &str) {
            std::fs::write(self.path(), text).unwrap();
        }

        /// Runs `init` with these answers, `""` for Enter, then end of input.
        async fn run(&self, answers: &[&str]) -> Outcome {
            let mut answers = answers.iter();
            let mut asked = Vec::new();
            let checked = RefCell::new(Vec::new());
            let failures = RefCell::new(self.failures.iter());
            let result = init_asking(
                Init {
                    config: self.path(),
                    target: self.target(),
                },
                &mut |question, default| {
                    asked.push(question.to_string());
                    Ok(answers.next().map(|answer| {
                        if let Some(text) = answer.strip_prefix("edit:") {
                            std::fs::write(self.path(), text).unwrap();
                            return "y".into();
                        }
                        if answer.is_empty() { default } else { answer }.to_string()
                    }))
                },
                |name| self.set.contains(&name),
                async |text, name, model| {
                    assert!(configured(text).is_ok());
                    checked.borrow_mut().push((name.into(), model.into()));
                    match failures.borrow_mut().next() {
                        Some(error) => bail!("{error}"),
                        None => Ok(()),
                    }
                },
            )
            .await;
            Outcome {
                result,
                config: std::fs::read_to_string(self.path()).ok(),
                asked,
                checked: checked.into_inner(),
            }
        }
    }

    const OPENAI: &str = "2";
    const OLLAMA: &str = "3";

    #[tokio::test]
    async fn a_fresh_config_gets_the_provider_and_a_default_agent() {
        let setup = Setup::new(&["ANTHROPIC_API_KEY"]);
        let done = setup.run(&["", "", "y"]).await;
        done.result.unwrap();
        assert_eq!(done.checked.len(), 1);
        assert_eq!(done.checked[0].0, "anthropic");
        let text = done.config.unwrap();
        // Only the reference, which is all it was ever given.
        assert!(text.contains("${ANTHROPIC_API_KEY}"), "{text}");
        assert!(text.starts_with("# Written by `zaun init`"), "{text}");
        let found = configured(&text).unwrap();
        assert_eq!(found.default_agent, Some(("anthropic".into(), None)));
        assert_eq!(found.providers[0].model.as_ref(), Some(&done.checked[0].1));
    }

    #[tokio::test]
    async fn a_missing_key_is_named_and_never_asked_for() {
        let done = Setup::new(&[]).run(&[OPENAI, "", "y"]).await;
        let error = done.result.unwrap_err().to_string();
        assert!(error.contains("OPENAI_API_KEY"), "{error}");
        assert_eq!(done.asked, ["Which one?"]);
        assert!(done.checked.is_empty() && done.config.is_none());

        // A local model needs none.
        let done = Setup::new(&[]).run(&[OLLAMA, "qwen3:4b", "y"]).await;
        done.result.unwrap();
        assert_eq!(done.checked, [("ollama".into(), "qwen3:4b".into())]);
        assert!(done.config.unwrap().contains("model = \"qwen3:4b\""));
    }

    #[tokio::test]
    async fn a_missing_component_says_how_to_build_it() {
        let setup = Setup::new(&["ANTHROPIC_API_KEY"]);
        std::fs::remove_dir_all(setup.target()).unwrap();
        let done = setup.run(&["", "", "y"]).await;
        let error = done.result.unwrap_err().to_string();
        assert!(
            error.contains("release/anthropic.wasm") && error.contains("build.sh"),
            "{error}"
        );
        assert!(done.config.is_none());
    }

    #[tokio::test]
    async fn a_failed_check_can_be_retried_with_another_model_or_stopped() {
        let mut setup = Setup::new(&["ANTHROPIC_API_KEY"]);
        setup.failures = vec!["no such model", "busy"];
        let done = setup.run(&["", "typo", "m", "right", "t", "y"]).await;
        done.result.unwrap();
        let models: Vec<_> = done.checked.iter().map(|(_, m)| m.as_str()).collect();
        assert_eq!(models, ["typo", "right", "right"]);
        assert!(done.config.unwrap().contains("model = \"right\""));

        let mut setup = Setup::new(&["ANTHROPIC_API_KEY"]);
        setup.failures = vec!["no such model"];
        let done = setup.run(&["", "typo", ""]).await;
        done.result.unwrap();
        assert!(done.config.is_none());
    }

    #[tokio::test]
    async fn a_model_the_config_already_uses_can_only_be_retried() {
        let mut setup = Setup::new(&[]);
        setup.failures = vec!["no such model"];
        // The default agent's own model, on a provider without one.
        let text = existing(&setup).replace("model = \"z\"\n", "");
        setup.write(&text);
        let done = setup.run(&["1", "m", "works"]).await;
        done.result.unwrap();
        assert_eq!(done.asked.last().unwrap(), "Try again, or stop? (t/s)");
        assert_eq!(done.checked, [("zed".into(), "override".into())]);
        assert_eq!(done.config, Some(text));
    }

    #[tokio::test]
    async fn a_missing_key_is_named_even_if_another_provider_is_broken() {
        let setup = Setup::new(&[]);
        let path = setup.target().join("wasm32-wasip2/release/anthropic.wasm");
        let text = existing(&setup).replace(path.to_str().unwrap(), "/missing.wasm");
        setup.write(&text);
        let done = setup.run(&["3", "1", "new", "", "y"]).await;
        let error = done.result.unwrap_err().to_string();
        assert!(error.contains("ANTHROPIC_API_KEY"), "{error}");
        assert!(done.checked.is_empty());
        assert_eq!(done.config, Some(text));
    }

    #[tokio::test]
    async fn anything_but_yes_saves_nothing() {
        for answers in [&["", "", "n"][..], &["", "", ""], &["", ""], &[""], &[]] {
            let done = Setup::new(&["ANTHROPIC_API_KEY"]).run(answers).await;
            done.result.unwrap();
            assert!(done.config.is_none(), "{answers:?}");
        }
    }

    #[tokio::test]
    async fn the_untouched_example_is_replaced_so_its_key_is_not_needed() {
        let setup = Setup::new(&["OPENAI_API_KEY"]);
        setup.write(BASE);
        let done = setup.run(&[OPENAI, "", "n"]).await;
        assert_eq!(done.config.as_deref(), Some(BASE));
        let done = setup.run(&[OPENAI, "", "y"]).await;
        done.result.unwrap();
        let found = configured(&done.config.unwrap()).unwrap();
        assert_eq!(found.default_agent, Some(("openai".into(), None)));
        assert_eq!(found.env_vars, ["OPENAI_API_KEY"]);
    }

    /// Two providers and an agent for each, through a gateway that adds the
    /// key, so no variable is needed.
    fn existing(setup: &Setup) -> String {
        let path = setup.target().join("wasm32-wasip2/release/anthropic.wasm");
        format!(
            "# mine\n[providers.anthropic]\npath = {path:?}\nmodel = \"a\"\n\
             allowed_hosts = [\"api.anthropic.com\"]\nbase_url = \"http://gateway.internal/a\"\n\n\
             [providers.zed]\npath = {path:?}\nmodel = \"z\"\nallowed_hosts = [\"z.com\"]\n\n\
             [agents.default]\nprovider = \"zed\"\nmodel = \"override\" # keep\n"
        )
    }

    #[tokio::test]
    async fn a_configured_provider_is_checked_as_its_agents_use_it_and_left_alone() {
        let setup = Setup::new(&[]);
        let text = existing(&setup);
        setup.write(&text);
        // The default agent's is first, with the model that agent uses.
        for (answer, checked) in [("1", ("zed", "override")), ("2", ("anthropic", "a"))] {
            let done = setup.run(&[answer]).await;
            done.result.unwrap();
            assert_eq!(done.checked, [(checked.0.into(), checked.1.into())]);
            assert_eq!(done.config.as_ref(), Some(&text));
        }
    }

    #[tokio::test]
    async fn adding_another_provider_keeps_what_was_there() {
        let setup = Setup::new(&["ANTHROPIC_API_KEY"]);
        let text = existing(&setup);
        setup.write(&text);
        // Both the usual name and the first one typed are taken.
        let done = setup.run(&["3", "1", "zed", "", "", "y"]).await;
        done.result.unwrap();
        assert_eq!(done.checked[0].0, "anthropic-2");
        let new = done.config.unwrap();
        let (before, after) = (configured(&text).unwrap(), configured(&new).unwrap());
        assert_eq!(after.default_agent, before.default_agent);
        assert_eq!(after.providers.len(), 3);
        for provider in before.providers {
            assert!(after.providers.contains(&provider));
        }
        assert!(
            new.contains("# mine\n") && new.contains("# keep\n"),
            "{new}"
        );
    }

    #[tokio::test]
    async fn a_name_that_cannot_be_one_is_refused_before_the_check() {
        let setup = Setup::new(&["ANTHROPIC_API_KEY"]);
        let text = existing(&setup);
        setup.write(&text);
        let done = setup.run(&["3", "1", "not a name", "", "y"]).await;
        assert!(done.result.is_err() && done.checked.is_empty());
        assert_eq!(done.config, Some(text));
    }

    #[tokio::test]
    async fn a_config_without_a_default_agent_gets_one() {
        let setup = Setup::new(&[]);
        let text = existing(&setup);
        let text = text.split("[agents.default]").next().unwrap();
        let text = text.replace("model = \"a\"\n", "");
        setup.write(&text);
        // It has no model of its own, so the agent says which.
        let done = setup.run(&["1", "chosen", "y"]).await;
        done.result.unwrap();
        let new = done.config.unwrap();
        assert!(new.starts_with(text.trim_end()), "{new}");
        let agent = Some(("anthropic".into(), Some("chosen".into())));
        assert_eq!(configured(&new).unwrap().default_agent, agent);
    }

    #[tokio::test]
    async fn an_edit_while_asking_is_not_overwritten() {
        let setup = Setup::new(&["ANTHROPIC_API_KEY"]);
        let done = setup.run(&["", "", "edit:# theirs\n"]).await;
        assert!(done.result.unwrap_err().to_string().contains("changed"));
        assert_eq!(done.config.as_deref(), Some("# theirs\n"));
    }

    #[test]
    fn every_kind_has_an_example() {
        for (_, kind) in KINDS {
            let table = example_table(kind, Path::new("target")).unwrap();
            let path = format!("target/wasm32-wasip2/release/{kind}.wasm");
            assert_eq!(table["path"].as_str(), Some(path.as_str()));
            assert!(table["model"].is_str(), "{kind}");
        }
    }
}
