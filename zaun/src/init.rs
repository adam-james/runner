//! `zaun init`: set up a provider and, in a new config, an agent that uses
//! it. Needs no model or daemon. It downloads the provider's component, unless
//! told to use one built here, and contacts nothing else. It never asks for a
//! key, only names the env var the config refers to. Nothing is saved, not even
//! the download, until the change has been shown and agreed to. Then it offers
//! to add the builder, whose tools are downloaded too.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use host::install::printable;
use host::review::{Configured, Provider, configured};
use toml_edit::{DocumentMut, Item, Table};

use crate::builder;
use crate::install::{default_store, fetch, insert_table, replace, store, stored_path};
use crate::oci::Reference;

/// Where the built-in providers' settings come from.
const EXAMPLES: &str = include_str!("../../zaun.full.example.toml");
/// Where they're downloaded from.
const PUBLISHED: &str = include_str!("../../providers/published.toml");
/// The workflow that releases them.
const SIGNER: &str = "github.com/adam-james/zaun/.github/workflows/release-tool.yml";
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
    /// Where the providers were built, to use those instead of downloading one.
    pub local: Option<PathBuf>,
    /// The ones to download, by kind.
    pub published: BTreeMap<String, Published>,
    /// Where downloads are kept.
    pub store: PathBuf,
    /// The daemon's, which the builder's directory is beside.
    pub data_dir: PathBuf,
    /// It isn't the usual one, so commands have to say so.
    pub other_data_dir: bool,
}

/// A released provider.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Published {
    #[serde(rename = "ref")]
    pub from: String,
    pub sha256: String,
}

/// The released providers by kind.
pub fn published() -> Result<BTreeMap<String, Published>> {
    toml::from_str(PUBLISHED).context("parsing the built-in providers")
}

/// What the provider `name` in the config `text` was downloaded as, if it was.
fn downloaded_as(text: &str, name: &str) -> Result<Option<Published>> {
    let config: toml::Table = toml::from_str(text).context("parsing config")?;
    let provider = &config["providers"][name];
    let field = |key: &str| provider.get(key).and_then(|value| value.as_str());
    let (Some(from), Some(sha256)) = (field("source"), field("sha256")) else {
        return Ok(None);
    };
    Ok(Some(Published {
        from: from.into(),
        sha256: host::install::normalize_digest(sha256).map_err(|e| anyhow::anyhow!("{e}"))?,
    }))
}

/// `get`s a provider, saying so.
async fn downloading(
    provider: &Published,
    get: impl AsyncFnOnce(&Published) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    println!("\nDownloading {}", printable(&provider.from));
    let bytes = get(provider).await.context(
        "couldn't get the provider. No changes saved. To use one you built from zaun's source, \
         run `zaun init --local` there",
    )?;
    println!("It's the released file, built by {SIGNER}.\n");
    Ok(bytes)
}

/// Downloads a provider, refusing it unless it's the file that was released
/// and the release workflow built it. Writes nothing.
pub async fn download(provider: &Published) -> Result<Vec<u8>> {
    let from = Reference::parse(&provider.from)?;
    let (bytes, ..) = fetch(&from, Some(&provider.sha256), Some(SIGNER)).await?;
    Ok(bytes)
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
    let Some(ready) = init_asking(&init, &mut ask, download).await? else {
        return Ok(());
    };
    let builder = match offer_builder(&init, &ready, &mut ask, builder::add).await? {
        Offer::There(name) => Some(name),
        Offer::Not(why) => {
            println!("{why}");
            None
        }
    };
    next(&init, &ready, builder.as_deref())
}

/// What came of offering the builder.
enum Offer {
    /// The config has one, with this name.
    There(String),
    /// It doesn't. Says so, and how to add it later.
    Not(String),
}

/// Offers to add the builder with `add`, unless there's one. The provider is
/// already saved, so failing to add it is only reported.
async fn offer_builder(
    init: &Init,
    ready: &Ready,
    ask: &mut Ask<'_>,
    add: impl AsyncFnOnce(builder::Add) -> Result<bool>,
) -> Result<Offer> {
    if let Some(name) = builder::existing(&ready.text, &init.data_dir)? {
        return Ok(Offer::There(name));
    }
    println!(
        "\nThe builder is an agent that helps you set up others. Tell it what you want, and it \
         proposes an agent for you to review. Adding it downloads its two tools, and shows what \
         they can reach before you decide."
    );
    let config: toml::Table = toml::from_str(&ready.text).context("parsing config")?;
    let agents = config.get("agents").and_then(|agents| agents.as_table());
    let taken = |name: &str| agents.is_some_and(|agents| agents.contains_key(name));
    // An agent on a provider without a model has to say which.
    let found = configured(&ready.text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let needs_model = provider(&ready.text, &ready.provider)?.model.is_none();
    let model = found
        .default_agent
        .filter(|(of, _)| needs_model && *of == ready.provider)
        .and_then(|(_, model)| model);
    // With what's been settled so far, or else what would be suggested.
    let later = |name: Option<&str>, model: Option<&str>| {
        let name = name.map_or_else(|| unused("builder", &taken), Into::into);
        let model = model.or(needs_model.then_some("MODEL"));
        let command = add_builder(init, ready, &name, model)?;
        anyhow::Ok(format!("To add it later: `{command}`."))
    };
    let not_added = |name: Option<&str>, model: Option<&str>| {
        anyhow::Ok(Offer::Not(format!("Not added. {}", later(name, model)?)))
    };

    if !yes(ask("Add the builder? [y/N]", "")?) {
        return not_added(None, model.as_deref());
    }
    let Some(name) = free_name("an agent named", "builder", &taken, ask)? else {
        return not_added(None, model.as_deref());
    };
    let model = if needs_model && model.is_none() {
        match ask_model(ask, "")? {
            Some(model) => Some(model),
            None => return not_added(Some(&name), None),
        }
    } else {
        model
    };
    println!();
    let added = add(builder::Add {
        name: name.clone(),
        provider: Some(ready.provider.clone()),
        model: model.clone(),
        config: init.config.clone(),
        store: init.store.clone(),
        data_dir: init.data_dir.clone(),
        yes: false,
    })
    .await;
    Ok(match added {
        Ok(true) => Offer::There(name),
        // The review has said that it wasn't.
        Ok(false) => Offer::Not(later(Some(&name), model.as_deref())?),
        Err(error) => Offer::Not(format!(
            "Couldn't add the builder: {}\nThe rest is set up. {}",
            printable(&format!("{error:#}")),
            later(Some(&name), model.as_deref())?
        )),
    })
}

/// `text` as one argument in a command to copy into a shell.
fn quoted(text: &str) -> String {
    let text = printable(text);
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:@%+=,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// How to run zaun for the same daemon.
fn zaun(init: &Init) -> String {
    if init.other_data_dir {
        let dir = init.data_dir.display().to_string();
        format!("zaun --data-dir {}", quoted(&dir))
    } else {
        "zaun".into()
    }
}

/// `--config`, for a command that looks for `zaun.toml` otherwise.
fn config_flag(init: &Init) -> String {
    if init.config == Path::new("zaun.toml") {
        return String::new();
    }
    format!(" --config {}", quoted(&init.config.display().to_string()))
}

/// The command that adds the builder as `init` would have.
fn add_builder(init: &Init, ready: &Ready, name: &str, model: Option<&str>) -> Result<String> {
    let mut command = format!("{} agents add-builder{}", zaun(init), config_flag(init));
    if name != "builder" {
        command += &format!(" --name {}", quoted(name));
    }
    let found = configured(&ready.text).map_err(|e| anyhow::anyhow!("{e}"))?;
    if found
        .default_agent
        .is_none_or(|(of, _)| of != ready.provider)
    {
        command += &format!(" --provider {}", quoted(&ready.provider));
    }
    if let Some(model) = model {
        command += &format!(" --model {}", quoted(model));
    }
    if init.store != default_store() {
        command += &format!(" --store {}", quoted(&init.store.display().to_string()));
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

/// The `usual` name, or with the first number that isn't `taken`.
fn unused(usual: &str, taken: &dyn Fn(&str) -> bool) -> String {
    std::iter::once(usual.to_string())
        .chain((2..).map(|n| format!("{usual}-{n}")))
        .find(|name| !taken(name))
        .expect("there's always another number")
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
        let free = unused(usual, taken);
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

/// Sets up the provider, asking with `ask` and downloading with `get`. `None`
/// if they stopped.
pub async fn init_asking(
    init: &Init,
    ask: &mut Ask<'_>,
    get: impl AsyncFnOnce(&Published) -> Result<Vec<u8>>,
) -> Result<Option<Ready>> {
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

    let Some(choice) = choose(&found, &shown, ask)? else {
        return stopped();
    };
    let mut downloaded = None;
    let (name, table) = match (choice, &init.local) {
        (Choice::Existing(name), local) => {
            let path = provider(&text, &name)?.path;
            if !Path::new(&path).is_file() {
                println!("Its file is missing: {}", printable(&path));
                let provider = match (downloaded_as(&text, &name)?, local) {
                    (Some(provider), None) => provider,
                    (from, _) => bail!(
                        "[providers.{name}] uses it, so the daemon can't start without it. Put it \
                         back: {}. No changes saved.",
                        if from.is_some() {
                            "it was downloaded, so run `zaun init` without --local"
                        } else {
                            "if you built it, run ./build.sh in zaun's repository"
                        }
                    ),
                };
                let bytes = downloading(&provider, get).await?;
                downloaded = Some((PathBuf::from(path), provider.sha256, bytes));
            }
            (name, None)
        }
        (Choice::New(name, kind), Some(target)) => {
            let path = target.join(format!("wasm32-wasip2/release/{kind}.wasm"));
            (name, Some(example_table(kind, &path, None)?))
        }
        (Choice::New(name, kind), None) => {
            let provider = init
                .published
                .get(kind)
                .with_context(|| format!("no released provider {kind}"))?;
            let bytes = downloading(provider, get).await?;
            let path = stored_path(&init.store, &provider.sha256)?;
            let table = example_table(kind, &path, Some(provider))?;
            downloaded = Some((path, provider.sha256.clone(), bytes));
            (name, Some(table))
        }
    };
    let unsaved = downloaded.as_ref().map(|(.., bytes)| bytes.as_slice());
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

    if unsaved.is_none() && !Path::new(&provider.path).is_file() {
        bail!(
            "there's no component at {}. Run ./build.sh in zaun's repository, and `zaun init \
             --local` from there, or leave out --local to download it. No changes saved.",
            printable(&provider.path)
        );
    }
    // Such as for a name that can't be one, before asking more.
    if is_new {
        review(&new, &name, unsaved, &shown).await?;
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
    review(&new, &name, unsaved, &shown).await?;
    let same = |a: &str, b: &str| configured(a).ok() == configured(b).ok();
    if new == text || (example && same(&new, BASE)) {
        if let Some((path, digest, bytes)) = &downloaded {
            let question = format!("Save it as {}? [y/N]", printable(&path.to_string_lossy()));
            if !yes(ask(&question, "")?) {
                return stopped();
            }
            store(path, digest, bytes)?;
            println!("Saved. {shown} stays as it was.");
        } else {
            println!("{shown} already has it, so there's nothing to save.");
        }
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
    // First, so the config never names a file that isn't there.
    if let Some((path, digest, bytes)) = &downloaded {
        store(path, digest, bytes)?;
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
/// the daemon would. `unsaved` is the provider's component if it's only been
/// downloaded.
async fn review(text: &str, name: &str, unsaved: Option<&[u8]>, shown: &str) -> Result<()> {
    let checked = host::review::setup(text, host::DEFAULT_AGENT, name, unsaved).await;
    checked.map_err(|e| anyhow::anyhow!("the daemon couldn't load {shown}: {e}. No changes saved."))
}

enum Choice {
    Existing(String),
    /// Its name, and which of `KINDS` it is.
    New(String, &'static str),
}

/// A provider that's there, the default agent's first, or a new one.
fn choose(found: &Configured, shown: &str, ask: &mut Ask<'_>) -> Result<Option<Choice>> {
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
    Ok(Some(Choice::New(name, kind)))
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
             `{} agents add NAME{} --provider {}{}`.",
            zaun(init),
            config_flag(init),
            quoted(name),
            // Without a model of its own, each agent has to say which.
            if chosen.model.is_none() {
                " --model MODEL"
            } else {
                ""
            }
        );
    }
    print!("{}", variables(shown, &found, &chosen));
    print!("{}", commands(init, builder));
    Ok(())
}

/// The commands to start with.
fn commands(init: &Init, builder: Option<&str>) -> String {
    let zaun = zaun(init);
    let config = quoted(&init.config.display().to_string());
    let mut out = format!(
        "\nStart the daemon:  {zaun} serve --config {config}\nThen chat:         {zaun} chat\n"
    );
    if let Some(builder) = builder {
        out += &format!(
            "Or add agents:     {zaun} chat --agent {}\n",
            quoted(builder)
        );
    }
    out += &format!(
        "\nIf it's already running, `{zaun} config reload` loads the change. A new or changed \
         variable needs a restart.\n"
    );
    out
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

/// A built-in provider's table, with its component at `path`, and what was
/// `published` there if it was downloaded.
fn example_table(kind: &str, path: &Path, published: Option<&Published>) -> Result<Table> {
    let examples: DocumentMut = EXAMPLES.parse().context("parsing the built-in examples")?;
    let example = examples["providers"][kind]
        .as_table()
        .with_context(|| format!("no example for provider {kind}"))?;
    // A new one, without the comment above it or its place in that file.
    let mut table = Table::new();
    let path = path
        .to_str()
        .context("the path to the provider isn't UTF-8")?;
    table.insert("path", toml_edit::value(path));
    if let Some(Published { from, sha256 }) = published {
        table.insert("sha256", toml_edit::value(sha256));
        table.insert("source", toml_edit::value(from));
        table.insert("signer", toml_edit::value(SIGNER));
    }
    for (key, item) in example.iter().filter(|(key, _)| *key != "path") {
        table.insert(key, item.clone());
    }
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

    /// The smallest component.
    const COMPONENT: &[u8] = b"\0asm\x0d\0\x01\0";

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
                std::fs::write(built.join(format!("{kind}.wasm")), COMPONENT).unwrap();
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

        /// To use the ones built here.
        fn init(&self) -> Init {
            Init {
                config: self.path(),
                local: Some(self.target()),
                published: published().unwrap(),
                store: self.dir.path().join("store"),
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
            let init = self.init();
            let (offer, adding, asked) = offer(&init, text, provider, answers, added).await;
            let name = match offer {
                Offer::There(name) => Some(name),
                Offer::Not(_) => None,
            };
            (name, adding, asked)
        }

        /// Runs `init --local` with these answers, `""` for Enter, then end
        /// of input.
        async fn run(&self, answers: &[&str]) -> Outcome {
            let get = async |_: &Published| panic!("it was to use the one built here");
            self.run_with(&self.init(), answers, get).await
        }

        /// Runs `init`, where downloading gives `download`.
        async fn run_downloading(&self, answers: &[&str], download: Result<Vec<u8>>) -> Outcome {
            let mut init = self.init();
            init.local = None;
            for provider in init.published.values_mut() {
                provider.sha256 = host::install::digest(COMPONENT);
            }
            self.run_with(&init, answers, async |_: &Published| download)
                .await
        }

        async fn run_with(
            &self,
            init: &Init,
            answers: &[&str],
            get: impl AsyncFnOnce(&Published) -> Result<Vec<u8>>,
        ) -> Outcome {
            let mut answers = answers.iter();
            let mut asked = Vec::new();
            let mut ask = |question: &str, default: &str| {
                asked.push(question.to_string());
                Ok(answers.next().map(|answer| {
                    if let Some(text) = answer.strip_prefix("edit:") {
                        std::fs::write(self.path(), text).unwrap();
                        return "y".into();
                    }
                    if answer.is_empty() { default } else { answer }.to_string()
                }))
            };
            let result = init_asking(init, &mut ask, get).await.map(|_| ());
            Outcome {
                result,
                config: std::fs::read_to_string(self.path()).ok(),
                asked,
            }
        }
    }

    async fn offer(
        init: &Init,
        text: &str,
        provider: &str,
        answers: &[&str],
        added: Result<bool>,
    ) -> (Offer, Option<builder::Add>, Vec<String>) {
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
        let name = offer_builder(init, &ready, &mut ask, async |add| {
            adding = Some(add);
            added
        })
        .await
        .unwrap();
        (name, adding, asked)
    }

    /// The arguments a shell would pass for the command in what was said after
    /// `offer`, which has to end without the builder.
    async fn later(
        init: &Init,
        text: &str,
        provider: &str,
        answers: &[&str],
        added: Result<bool>,
    ) -> Vec<String> {
        let (Offer::Not(said), ..) = offer(init, text, provider, answers, added).await else {
            panic!("it was added");
        };
        arguments(said.split('`').nth(1).unwrap())
    }

    fn arguments(command: &str) -> Vec<String> {
        let script = format!("zaun() {{ printf '%s\\n' \"$@\"; }}; {command}");
        let out = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{command}");
        let out = String::from_utf8(out.stdout).unwrap();
        out.lines().map(Into::into).collect()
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

    #[tokio::test]
    async fn a_downloaded_provider_is_saved_only_on_a_yes_and_pinned() {
        let setup = Setup::new();
        // Nothing built here is used.
        std::fs::remove_dir_all(setup.target()).unwrap();
        let store = setup.init().store;
        for answers in [&["", "", "n"][..], &["", ""], &["", "", "edit:# theirs\n"]] {
            let done = setup.run_downloading(answers, Ok(COMPONENT.to_vec())).await;
            assert_eq!(
                done.result.is_err(),
                answers.len() == 3 && answers[2] != "n"
            );
            assert!(!store.exists(), "{answers:?}");
        }
        std::fs::remove_file(setup.path()).unwrap();
        let download = Ok(COMPONENT.to_vec());
        let done = setup.run_downloading(&[OPENAI, "", "y"], download).await;
        done.result.unwrap();
        let text = done.config.unwrap();
        let config: toml::Table = toml::from_str(&text).unwrap();
        let provider = &config["providers"]["openai"];
        let path = Path::new(provider["path"].as_str().unwrap());
        assert!(path.is_absolute() && path.starts_with(&store), "{text}");
        assert_eq!(std::fs::read(path).unwrap(), COMPONENT);
        let digest = host::install::digest(COMPONENT);
        assert_eq!(provider["sha256"].as_str(), Some(digest.as_str()));
        assert_eq!(provider["signer"].as_str(), Some(SIGNER));
        // What it may reach is zaun's to say.
        assert_eq!(
            provider["allowed_hosts"][0].as_str(),
            Some("api.openai.com")
        );
        assert!(text.contains("${OPENAI_API_KEY}"), "{text}");
    }

    #[tokio::test]
    async fn a_missing_download_is_restored_on_a_yes() {
        let setup = Setup::new();
        let get = || Ok(COMPONENT.to_vec());
        let done = setup.run_downloading(&[OLLAMA, "", "y"], get()).await;
        let text = done.config.unwrap();
        let path = configured(&text).unwrap().providers[0].path.clone();
        let path = Path::new(&path);
        std::fs::remove_file(path).unwrap();
        // The default agent uses it, so nothing else would load either.
        for answers in [&["1", "n"][..], &["1"]] {
            let done = setup.run_downloading(answers, get()).await;
            done.result.unwrap();
            assert!(!path.exists(), "{answers:?}");
        }
        // Another file there wouldn't be the one it was set up with.
        let other = setup
            .run_downloading(&["1", "y"], Ok(b"another".to_vec()))
            .await;
        assert!(other.result.is_err() && !path.exists());
        let done = setup.run_downloading(&["1", "y"], get()).await;
        done.result.unwrap();
        assert_eq!(done.config.as_ref(), Some(&text));
        assert_eq!(std::fs::read(path).unwrap(), COMPONENT);

        // Adding another that's the same file puts it back for both.
        std::fs::remove_file(path).unwrap();
        let done = setup
            .run_downloading(&["2", OLLAMA, "", "", "y"], get())
            .await;
        done.result.unwrap();
        assert_eq!(
            configured(&done.config.unwrap()).unwrap().providers.len(),
            2
        );
        assert!(path.exists());
    }

    #[tokio::test]
    async fn a_missing_provider_that_was_not_downloaded_says_to_put_it_back() {
        let setup = Setup::new();
        let text = existing(&setup);
        setup.write(&text);
        std::fs::remove_dir_all(setup.target()).unwrap();
        let get = Err(anyhow::anyhow!("nothing says where it's from"));
        let done = setup.run_downloading(&["1", "y"], get).await;
        let error = format!("{:#}", done.result.unwrap_err());
        assert!(error.contains("Put it back"), "{error}");
        assert_eq!(done.config, Some(text));
    }

    #[tokio::test]
    async fn a_download_that_is_not_the_released_file_is_not_used() {
        let setup = Setup::new();
        for download in [Ok(b"another".to_vec()), Err(anyhow::anyhow!("offline"))] {
            let done = setup.run_downloading(&["", "", "y"], download).await;
            let error = format!("{:#}", done.result.unwrap_err());
            assert!(error.contains("No changes saved"), "{error}");
            assert!(done.config.is_none());
            assert!(!setup.init().store.exists());
        }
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

    fn offline() -> Result<bool> {
        Err(anyhow::anyhow!("offline"))
    }

    const ADD: [&str; 2] = ["agents", "add-builder"];

    #[tokio::test]
    async fn adding_it_later_uses_a_name_that_is_free() {
        let setup = Setup::new();
        let mut init = setup.init();
        init.config = "zaun.toml".into();
        init.store = default_store();
        let text = existing(&setup);
        assert_eq!(later(&init, &text, "zed", &["n"], offline()).await, ADD);
        assert_eq!(later(&init, &text, "zed", &["y"], offline()).await, ADD);
        let text = text + "[agents.builder]\nprovider = \"zed\"\n";
        // Declined, left at the name, turned down in the review, or failed.
        for (answers, added, name) in [
            (&["n"][..], offline(), "builder-2"),
            (&["y"], offline(), "builder-2"),
            (&["y", "helper"], Ok(false), "helper"),
            (&["y", "helper"], offline(), "helper"),
        ] {
            let command = later(&init, &text, "zed", answers, added).await;
            assert_eq!(command, [&ADD[..], &["--name", name]].concat());
        }
    }

    #[tokio::test]
    async fn adding_it_later_says_the_model_if_the_provider_has_none() {
        let setup = Setup::new();
        let mut init = setup.init();
        init.config = "zaun.toml".into();
        init.store = default_store();
        let text = existing(&setup);
        let text = text
            .replace("model = \"a\"\n", "")
            .replace("model = \"z\"\n", "");
        // The default agent's.
        for answer in ["n", "y"] {
            let command = later(&init, &text, "zed", &[answer], offline()).await;
            assert_eq!(command, [&ADD[..], &["--model", "override"]].concat());
        }
        // Only known once it's been typed.
        for (answers, model) in [
            (&["n"][..], "MODEL"),
            (&["y"], "MODEL"),
            (&["y", "my model"], "my model"),
        ] {
            let command = later(&init, &text, "anthropic", answers, offline()).await;
            let flags = ["--provider", "anthropic", "--model", model];
            assert_eq!(command, [&ADD[..], &flags].concat());
        }
    }

    #[tokio::test]
    async fn paths_in_commands_survive_a_shell() {
        let setup = Setup::new();
        let mut init = setup.init();
        init.config = "my config's $HOME.toml".into();
        init.data_dir = "/tmp/my data".into();
        init.store = "custom store".into();
        init.other_data_dir = true;
        let text = existing(&setup);
        let data = ["--data-dir", "/tmp/my data"];
        let config = ["--config", "my config's $HOME.toml"];
        for answer in ["n", "y"] {
            let command = later(&init, &text, "zed", &[answer], offline()).await;
            let store = ["--store", "custom store"];
            assert_eq!(command, [&data[..], &ADD, &config, &store].concat());
        }
        let text = commands(&init, Some("builder"));
        let command = |label: &str| {
            let line = text.lines().find_map(|line| line.strip_prefix(label));
            arguments(line.unwrap())
        };
        let serve = [&data[..], &["serve"], &config].concat();
        assert_eq!(command("Start the daemon:"), serve);
        assert_eq!(command("Then chat:"), [&data[..], &["chat"]].concat());
        let chat = [&data[..], &["chat", "--agent", "builder"]].concat();
        assert_eq!(command("Or add agents:"), chat);
        let reload = arguments(text.split('`').nth(1).unwrap());
        assert_eq!(reload, [&data[..], &["config", "reload"]].concat());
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
            let released = &published().unwrap()[kind];
            let from = Reference::parse(&released.from).unwrap().to_string();
            let name = format!("ghcr.io/adam-james/zaun/provider-{kind}:");
            assert!(from.starts_with(&name), "{from}");
            let digest = host::install::normalize_digest(&released.sha256).unwrap();
            assert_eq!(digest, released.sha256);
            let table = example_table(kind, Path::new("a.wasm"), Some(released)).unwrap();
            assert_eq!(table["path"].as_str(), Some("a.wasm"));
            assert_eq!(table["sha256"].as_str(), Some(digest.as_str()));
            assert!(table["model"].is_str(), "{kind}");
        }
    }
}
