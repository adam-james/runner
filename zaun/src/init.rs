//! `zaun init`: set up a provider and, in a new config, an agent that uses
//! it. Runs locally, needing no model or daemon, and contacts nothing. It
//! never asks for a key, only names the env var the config refers to. Nothing
//! is saved until the change has been shown and agreed to. Then it offers to
//! add the builder, whose tools are downloaded.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use host::install::printable;
use host::review::{Configured, Provider, configured};
use toml_edit::{DocumentMut, Item, Table};

use crate::builder;
use crate::install::{default_store, insert_table, replace};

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
    /// The daemon's, which the builder's directory is beside.
    pub data_dir: PathBuf,
    /// It isn't the usual one, so commands have to say so.
    pub other_data_dir: bool,
}

/// A config that's as it should be, and the provider chosen.
pub struct Ready {
    shown: String,
    text: String,
    provider: String,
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
    let Some(ready) = init_asking(&init, &mut ask).await? else {
        return Ok(());
    };
    let builder = offer_builder(&init, &ready, &mut ask, builder::add).await?;
    next(&init, &ready, builder.as_deref())
}

/// Offers to add the builder with `add`, unless there's one. Returns its name
/// if there is now. The provider is already saved, so failing to add it is
/// only reported.
async fn offer_builder(
    init: &Init,
    ready: &Ready,
    ask: &mut Ask<'_>,
    add: impl AsyncFnOnce(builder::Add) -> Result<bool>,
) -> Result<Option<String>> {
    if let Some(name) = builder::existing(&ready.text, &init.data_dir)? {
        return Ok(Some(name));
    }
    println!(
        "\nThe builder is an agent that helps you set up others. Tell it what you want, and it \
         proposes an agent for you to review. Adding it downloads its two tools, and shows what \
         they can reach before you decide."
    );
    if !yes(ask("Add the builder? [y/N]", "")?) {
        println!(
            "Not added. To add it later: `{}`.",
            add_builder(init, ready)?
        );
        return Ok(None);
    }
    let config: toml::Table = toml::from_str(&ready.text).context("parsing config")?;
    let agents = config.get("agents").and_then(|agents| agents.as_table());
    let taken = |name: &str| agents.is_some_and(|agents| agents.contains_key(name));
    let Some(name) = free_name("an agent named", "builder", &taken, ask)? else {
        return Ok(None);
    };
    // An agent on a provider without a model has to say which.
    let found = configured(&ready.text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let model = match (
        provider(&ready.text, &ready.provider)?.model,
        found.default_agent,
    ) {
        (Some(_), _) => None,
        (None, Some((of, Some(model)))) if of == ready.provider => Some(model),
        _ => match ask_model(ask, "")? {
            Some(model) => Some(model),
            None => return Ok(None),
        },
    };
    println!();
    let added = add(builder::Add {
        name: name.clone(),
        provider: Some(ready.provider.clone()),
        model,
        config: init.config.clone(),
        store: default_store(),
        data_dir: init.data_dir.clone(),
        yes: false,
    })
    .await;
    match added {
        Ok(added) => Ok(added.then_some(name)),
        Err(error) => {
            println!(
                "Couldn't add the builder: {}\nThe rest is set up. To try again: `{}`.",
                printable(&format!("{error:#}")),
                add_builder(init, ready)?
            );
            Ok(None)
        }
    }
}

/// How to run zaun for the same daemon.
fn zaun(init: &Init) -> String {
    if init.other_data_dir {
        let dir = printable(&init.data_dir.display().to_string());
        format!("zaun --data-dir {dir}")
    } else {
        "zaun".into()
    }
}

/// The command that adds the builder as `init` would have.
fn add_builder(init: &Init, ready: &Ready) -> Result<String> {
    let mut command = format!("{} agents add-builder", zaun(init));
    if init.config != Path::new("zaun.toml") {
        command += &format!(" --config {}", ready.shown);
    }
    let found = configured(&ready.text).map_err(|e| anyhow::anyhow!("{e}"))?;
    if found
        .default_agent
        .is_none_or(|(of, _)| of != ready.provider)
    {
        command += &format!(" --provider {}", printable(&ready.provider));
    }
    Ok(command)
}

fn yes(answer: Option<String>) -> bool {
    answer.is_some_and(|a| matches!(a.to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn ask_model(ask: &mut Ask<'_>, default: &str) -> Result<Option<String>> {
    loop {
        match ask("Model?", default)? {
            Some(model) if model.is_empty() => println!("A model is needed."),
            answer => return Ok(answer),
        }
    }
}

/// The `usual` name, or another if that's `taken`. `what` is what has it.
fn free_name(
    what: &str,
    usual: &str,
    taken: &dyn Fn(&str) -> bool,
    ask: &mut Ask<'_>,
) -> Result<Option<String>> {
    let mut name = usual.to_string();
    while taken(&name) {
        let free = (2..)
            .map(|n| format!("{usual}-{n}"))
            .find(|name| !taken(name))
            .expect("there's always another number");
        println!("There's already {what} {name}, which stays as it is.");
        match ask("Name for the new one?", &free)? {
            Some(answer) => name = answer,
            None => return Ok(None),
        }
    }
    Ok(Some(name))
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

/// Sets up the provider, asking with `ask`. `None` if they stopped.
pub async fn init_asking(init: &Init, ask: &mut Ask<'_>) -> Result<Option<Ready>> {
    let path = &init.config;
    let shown = printable(&path.display().to_string());
    let read = || match std::fs::read_to_string(path) {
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
    // Such as for a name that can't be one, before asking more.
    if is_new {
        review(&new, &name, &shown).await?;
    }

    // One that's already there keeps its model, or its lack of one: then the
    // new agent says which.
    if is_new || (adds_agent && provider.model.is_none()) {
        let Some(model) = ask_model(ask, provider.model.as_deref().unwrap_or_default())? else {
            return stopped();
        };
        new = if is_new {
            with_model(&new, "providers", &name, &model)?
        } else {
            with_model(&new, "agents", host::DEFAULT_AGENT, &model)?
        };
    }
    // As the daemon will read it.
    review(&new, &name, &shown).await?;
    let same = |a: &str, b: &str| configured(a).ok() == configured(b).ok();
    if new == text || (example && same(&new, BASE)) {
        println!("{shown} already has it, so there's nothing to save.");
        return Ok(Some(Ready {
            shown,
            text: new,
            provider: name,
        }));
    }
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
    if !yes(answer) {
        return stopped();
    }
    if read()? != original {
        bail!("{shown} changed in the meantime; run `zaun init` again. No changes saved.");
    }
    if text.is_empty() {
        new = format!("{HEADER}{new}");
    }
    replace(path, &new)?;
    println!("Saved.");
    Ok(Some(Ready {
        shown,
        text: new,
        provider: name,
    }))
}

/// Checks the config `text`, its default agent and the provider `name`, as
/// the daemon would.
async fn review(text: &str, name: &str, shown: &str) -> Result<()> {
    let checked = match host::review::agent(text, host::DEFAULT_AGENT).await {
        Ok(_) => host::review::provider(text, name).await,
        Err(e) => Err(e),
    };
    checked.map_err(|e| anyhow::anyhow!("the daemon couldn't load {shown}: {e}. No changes saved."))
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
        let Some(i) = pick("Use one, or add another?", providers.len() + 1, ask)? else {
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
    let Some(name) = free_name("a provider named", kind, &taken, ask)? else {
        return Ok(None);
    };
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

fn stopped() -> Result<Option<Ready>> {
    println!("Stopped. No changes saved.");
    Ok(None)
}

/// What to do once the config is as it should be, with a builder if it has one.
fn next(init: &Init, ready: &Ready, builder: Option<&str>) -> Result<()> {
    let Ready {
        shown,
        text,
        provider: name,
    } = ready;
    let found = configured(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let chosen = provider(text, name)?;
    if let Some((of, _)) = &found.default_agent
        && of != name
    {
        println!(
            "The default agent uses {of}. For an agent that uses this one: \
             `zaun agents add NAME --provider {name}{}`.",
            // Without a model of its own, each agent has to say which.
            if chosen.model.is_none() {
                " --model MODEL"
            } else {
                ""
            }
        );
    }
    print!("{}", variables(shown, &found, &chosen));
    let zaun = zaun(init);
    println!("\nStart the daemon:  {zaun} serve --config {shown}\nThen chat:         {zaun} chat");
    if let Some(builder) = builder {
        println!(
            "Or add agents:     {zaun} chat --agent {}",
            printable(builder)
        );
    }
    println!(
        "\nIf it's already running, `{zaun} config reload` loads the change. A new or changed \
         variable needs a restart."
    );
    Ok(())
}

/// Which env vars to set: the chosen provider's keys, then the names of any
/// others the config refers to. It doesn't look at whether they're set, as
/// the daemon may start somewhere else.
fn variables(shown: &str, found: &Configured, chosen: &Provider) -> String {
    let mut out = String::new();
    if !chosen.keys.is_empty() {
        out += "\nSet this where the daemon starts, with your own key:\n";
        for name in &chosen.keys {
            out += &format!("  export {name}='...'\n");
        }
        out += &format!(
            "If a gateway adds the key instead, set base_url and remove headers in \
             [providers.{}]. See docs/configuration.md.\n",
            chosen.name
        );
    }
    let others: Vec<_> = found
        .env_vars
        .iter()
        .filter(|name| !chosen.keys.contains(name))
        .map(String::as_str)
        .collect();
    if !others.is_empty() {
        out += &format!(
            "\n{shown} also refers to these, and the daemon won't start without them: {}\n",
            others.join(", ")
        );
    }
    out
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
    use super::*;

    /// A config folder with built components, and what `init` was told.
    struct Setup {
        dir: tempfile::TempDir,
    }

    struct Outcome {
        result: Result<()>,
        config: Option<String>,
        asked: Vec<String>,
    }

    impl Setup {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let built = dir.path().join("built/wasm32-wasip2/release");
            std::fs::create_dir_all(&built).unwrap();
            for (_, kind) in KINDS {
                // The smallest component.
                std::fs::write(built.join(format!("{kind}.wasm")), b"\0asm\x0d\0\x01\0").unwrap();
            }
            Self { dir }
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
        fn init(&self) -> Init {
            Init {
                config: self.path(),
                target: self.target(),
                data_dir: self.dir.path().join("data"),
                other_data_dir: false,
            }
        }

        /// Offers the builder in the config `text`, where adding it ends with
        /// `added`. Returns its name, what was to be added, and what was asked.
        async fn offer(
            &self,
            text: &str,
            provider: &str,
            answers: &[&str],
            added: Result<bool>,
        ) -> (Option<String>, Option<builder::Add>, Vec<String>) {
            let ready = Ready {
                shown: "zaun.toml".into(),
                text: text.into(),
                provider: provider.into(),
            };
            let (mut adding, mut asked) = (None, Vec::new());
            let mut answers = answers.iter();
            let mut ask = |question: &str, default: &str| {
                asked.push(question.to_string());
                Ok(answers
                    .next()
                    .map(|a| if a.is_empty() { default } else { a }.to_string()))
            };
            let name = offer_builder(&self.init(), &ready, &mut ask, async |add| {
                adding = Some(add);
                added
            })
            .await
            .unwrap();
            (name, adding, asked)
        }

        async fn run(&self, answers: &[&str]) -> Outcome {
            let mut answers = answers.iter();
            let mut asked = Vec::new();
            let result = init_asking(&self.init(), &mut |question, default| {
                asked.push(question.to_string());
                Ok(answers.next().map(|answer| {
                    if let Some(text) = answer.strip_prefix("edit:") {
                        std::fs::write(self.path(), text).unwrap();
                        return "y".into();
                    }
                    if answer.is_empty() { default } else { answer }.to_string()
                }))
            })
            .await
            .map(|_| ());
            Outcome {
                result,
                config: std::fs::read_to_string(self.path()).ok(),
                asked,
            }
        }
    }

    const OPENAI: &str = "2";
    const OLLAMA: &str = "3";

    #[tokio::test]
    async fn a_fresh_config_gets_the_provider_and_a_default_agent() {
        let setup = Setup::new();
        let done = setup.run(&["", "", "y"]).await;
        done.result.unwrap();
        let text = done.config.unwrap();
        // Only the reference, which is all it was ever given.
        assert!(text.contains("${ANTHROPIC_API_KEY}"), "{text}");
        assert!(text.starts_with("# Written by `zaun init`"), "{text}");
        let found = configured(&text).unwrap();
        assert_eq!(found.default_agent, Some(("anthropic".into(), None)));
        assert!(found.providers[0].model.is_some());
    }

    #[tokio::test]
    async fn a_local_model_needs_no_key() {
        let done = Setup::new().run(&[OLLAMA, "qwen3:4b", "y"]).await;
        done.result.unwrap();
        let text = done.config.unwrap();
        assert!(text.contains("model = \"qwen3:4b\""), "{text}");
        assert!(configured(&text).unwrap().providers[0].keys.is_empty());
    }

    #[test]
    fn only_header_variables_are_called_keys_and_the_rest_are_named() {
        let found = configured(
            "[providers.claude]\npath = \"a.wasm\"\nallowed_hosts = [\"a.com\"]\n\
             headers = { x = { value = \"${A_KEY}\", hosts = [\"a.com\"] } }\n\
             [providers.local]\npath = \"a.wasm\"\ndir = \"${HOME}/data\"\n",
        )
        .unwrap();
        let [claude, local] = &found.providers[..] else {
            panic!("{found:?}");
        };
        let text = variables("zaun.toml", &found, local);
        assert!(!text.contains("export"), "{text}");
        assert!(text.contains("them: A_KEY, HOME\n"), "{text}");
        let text = variables("zaun.toml", &found, claude);
        assert!(text.contains("export A_KEY="), "{text}");
        assert!(text.contains("them: HOME\n"), "{text}");
    }

    #[tokio::test]
    async fn a_missing_component_says_how_to_build_it() {
        let setup = Setup::new();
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
    async fn a_corrupt_component_is_refused_even_if_the_default_agent_uses_another() {
        let setup = Setup::new();
        let text = existing(&setup);
        setup.write(&text);
        let built = setup.target().join("wasm32-wasip2/release/ollama.wasm");
        std::fs::write(built, "not a component").unwrap();
        let done = setup.run(&["3", OLLAMA, "", "y"]).await;
        let error = done.result.unwrap_err().to_string();
        assert!(error.contains("ollama.wasm"), "{error}");
        assert_eq!(done.config, Some(text));
    }

    #[tokio::test]
    async fn anything_but_yes_saves_nothing() {
        for answers in [&["", "", "n"][..], &["", "", ""], &["", ""], &[""], &[]] {
            let done = Setup::new().run(answers).await;
            done.result.unwrap();
            assert!(done.config.is_none(), "{answers:?}");
        }
    }

    #[tokio::test]
    async fn the_untouched_example_is_replaced_so_its_key_is_not_needed() {
        let setup = Setup::new();
        setup.write(BASE);
        let done = setup.run(&[OPENAI, "", "n"]).await;
        assert_eq!(done.config.as_deref(), Some(BASE));
        let done = setup.run(&[OPENAI, "", "y"]).await;
        done.result.unwrap();
        let found = configured(&done.config.unwrap()).unwrap();
        assert_eq!(found.default_agent, Some(("openai".into(), None)));
        assert_eq!(found.providers.len(), 1);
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
    async fn a_configured_provider_is_left_alone() {
        let setup = Setup::new();
        let text = existing(&setup);
        setup.write(&text);
        for answer in ["1", "2"] {
            let done = setup.run(&[answer]).await;
            done.result.unwrap();
            assert_eq!(done.asked.len(), 1);
            assert_eq!(done.config.as_ref(), Some(&text));
        }
    }

    #[tokio::test]
    async fn adding_another_provider_keeps_what_was_there() {
        let setup = Setup::new();
        let text = existing(&setup);
        setup.write(&text);
        // Both the usual name and the first one typed are taken.
        let done = setup.run(&["3", "1", "zed", "", "", "y"]).await;
        done.result.unwrap();
        let new = done.config.unwrap();
        let (before, after) = (configured(&text).unwrap(), configured(&new).unwrap());
        assert_eq!(after.default_agent, before.default_agent);
        assert_eq!(after.providers.len(), 3);
        assert!(after.providers.iter().any(|p| p.name == "anthropic-2"));
        for provider in before.providers {
            assert!(after.providers.contains(&provider));
        }
        assert!(
            new.contains("# mine\n") && new.contains("# keep\n"),
            "{new}"
        );
    }

    #[tokio::test]
    async fn a_name_that_cannot_be_one_is_refused() {
        let setup = Setup::new();
        let text = existing(&setup);
        setup.write(&text);
        let done = setup.run(&["3", "1", "not a name", "", "y"]).await;
        assert!(done.result.is_err());
        assert_eq!(done.config, Some(text));
    }

    #[tokio::test]
    async fn a_config_without_a_default_agent_gets_one() {
        let setup = Setup::new();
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
        let setup = Setup::new();
        let done = setup.run(&["", "", "edit:# theirs\n"]).await;
        assert!(done.result.unwrap_err().to_string().contains("changed"));
        assert_eq!(done.config.as_deref(), Some("# theirs\n"));
    }

    #[tokio::test]
    async fn the_builder_is_added_only_on_a_yes_and_uses_the_chosen_provider() {
        let setup = Setup::new();
        let text = existing(&setup);
        for answers in [&[][..], &[""], &["n"]] {
            let (name, adding, _) = setup.offer(&text, "anthropic", answers, Ok(true)).await;
            assert!(name.is_none() && adding.is_none(), "{answers:?}");
        }
        // The default agent uses another.
        let (name, adding, asked) = setup.offer(&text, "anthropic", &["y"], Ok(true)).await;
        let adding = adding.unwrap();
        assert_eq!(name.as_deref(), Some("builder"));
        assert_eq!(adding.provider.as_deref(), Some("anthropic"));
        assert_eq!((adding.model, adding.yes), (None, false));
        assert_eq!(adding.data_dir, setup.dir.path().join("data"));
        assert_eq!(asked.len(), 1);
        // Turned down in the review, or it couldn't be downloaded.
        for added in [Ok(false), Err(anyhow::anyhow!("offline"))] {
            let (name, adding, _) = setup.offer(&text, "anthropic", &["y"], added).await;
            assert!(name.is_none() && adding.is_some());
        }
    }

    #[test]
    fn the_command_to_add_the_builder_later_says_what_is_not_usual() {
        let setup = Setup::new();
        let mut init = setup.init();
        init.config = "zaun.toml".into();
        let mut ready = Ready {
            shown: "zaun.toml".into(),
            text: existing(&setup),
            provider: "zed".into(),
        };
        let command = add_builder(&init, &ready).unwrap();
        assert_eq!(command, "zaun agents add-builder");
        init.config = "b.toml".into();
        init.data_dir = "/d".into();
        init.other_data_dir = true;
        ready.shown = "b.toml".into();
        ready.provider = "anthropic".into();
        let command = add_builder(&init, &ready).unwrap();
        assert_eq!(
            command,
            "zaun --data-dir /d agents add-builder --config b.toml --provider anthropic"
        );
    }

    #[tokio::test]
    async fn an_agent_named_builder_keeps_its_name() {
        let setup = Setup::new();
        let text = existing(&setup) + "[agents.builder]\nprovider = \"zed\"\n";
        let (name, ..) = setup.offer(&text, "zed", &["y", ""], Ok(true)).await;
        assert_eq!(name.as_deref(), Some("builder-2"));
        let (name, ..) = setup
            .offer(&text, "zed", &["y", "builder", "helper"], Ok(true))
            .await;
        assert_eq!(name.as_deref(), Some("helper"));
    }

    #[tokio::test]
    async fn a_builder_on_a_provider_without_a_model_is_given_one() {
        let setup = Setup::new();
        let text = existing(&setup);
        let text = text
            .replace("model = \"a\"\n", "")
            .replace("model = \"z\"\n", "");
        let (_, adding, _) = setup.offer(&text, "zed", &["y"], Ok(true)).await;
        let model = adding.unwrap().model;
        assert_eq!(model.as_deref(), Some("override"), "the default agent's");
        let answers = ["y", "", "chosen"];
        let (_, adding, _) = setup.offer(&text, "anthropic", &answers, Ok(true)).await;
        assert_eq!(adding.unwrap().model.as_deref(), Some("chosen"));
    }

    #[tokio::test]
    async fn a_builder_that_is_there_is_not_offered_again() {
        let setup = Setup::new();
        let dir = setup.dir.path().join("data-builder");
        let text = existing(&setup)
            + &format!(
                "[agents.helper]\nprovider = \"zed\"\ntools = [\"read_setup\", \"propose_changes\"]\n\
                 [tools.read_setup]\npath = \"a.wasm\"\ndir = {dir:?}\n\
                 [tools.propose_changes]\npath = \"b.wasm\"\n"
            );
        let (name, adding, asked) = setup.offer(&text, "zed", &["y"], Ok(true)).await;
        assert_eq!(name.as_deref(), Some("helper"));
        assert!(adding.is_none() && asked.is_empty());
        // Another daemon's, which this one's summary wouldn't reach.
        let other = text.replace("data-builder", "other-builder");
        let (name, adding, _) = setup.offer(&other, "zed", &["y"], Ok(true)).await;
        assert_eq!(name.as_deref(), Some("builder"));
        assert!(adding.is_some());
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
