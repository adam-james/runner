//! `zaun tools search`: find a tool among the config's own, then in a
//! catalog of published ones. A catalog entry copies what a component says
//! and asks for, so it's only a hint: `zaun tools add` reads the component
//! itself, checks its SHA-256 and asks. `zaun tools catalog` writes
//! entries from the components, so none is written by hand.

use std::path::Path;

use anyhow::{Context, Result, bail};
use host::install::{Grant, printable};
use host::review::Installed;

use crate::install::{access, purpose};
use crate::oci::{Reference, Registry};

/// The catalog of this repo's released tools.
const BUILT_IN: &str = include_str!("../../tools/catalog.toml");

/// A `[<name>]` table in the catalog.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    description: String,
    /// The OCI reference it's published at.
    #[serde(rename = "ref")]
    reference: String,
    sha256: String,
    /// The manifest inside the component.
    #[serde(default)]
    manifest: toml::Table,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct Entry {
    pub name: String,
    pub description: String,
    /// An OCI reference.
    pub from: String,
    pub sha256: String,
    pub manifest: toml::Table,
    /// The command that installs it.
    add: String,
    #[serde(skip)]
    allowed_hosts: Vec<String>,
    #[serde(skip)]
    grants: Vec<Grant>,
}

impl Entry {
    /// The env vars whose values it asks to send.
    pub fn env_vars(&self) -> Vec<String> {
        let headers = self.grants.iter().filter_map(|grant| match grant {
            Grant::Header { env_vars, .. } => Some(env_vars.clone()),
            Grant::Dir { .. } => None,
        });
        headers.flatten().collect()
    }
}

/// Reads a catalog, refusing one with an entry `tools add` would refuse or
/// whose command isn't safe to paste into a shell.
fn parse(text: &str) -> Result<Vec<Entry>> {
    // Errors quote the catalog.
    let raw: std::collections::BTreeMap<String, RawEntry> = toml::from_str(text)
        .map_err(|e| anyhow::anyhow!("parsing catalog: {}", printable(&e.to_string())))?;
    raw.into_iter()
        .map(|(name, raw)| {
            entry(&name, raw).with_context(|| format!("catalog entry '{}'", printable(&name)))
        })
        .collect()
}

fn entry(name: &str, raw: RawEntry) -> Result<Entry> {
    check_name(name)?;
    let from = Reference::parse(&raw.reference)?.to_string();
    if !from
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-._~:/%+@=,".contains(c))
    {
        bail!("where it's published has characters a shell could act on");
    }
    let sha256 =
        host::install::normalize_digest(&raw.sha256).map_err(|e| anyhow::anyhow!("{e}"))?;
    let (allowed_hosts, grants) =
        host::install::listed(&raw.manifest).map_err(|e| anyhow::anyhow!("{e}"))?;
    let hex = sha256.trim_start_matches("sha256:");
    Ok(Entry {
        add: format!("zaun tools add {name} {from} --sha256 {hex}"),
        name: name.to_string(),
        description: raw.description,
        from,
        sha256,
        manifest: raw.manifest,
        allowed_hosts,
        grants,
    })
}

/// A name `tools add` takes, that a shell or it can't read as an option.
fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        bail!("a tool's name is 1–64 letters, digits, '-' or '_', and doesn't start with '-'");
    }
    Ok(())
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// How well a tool matches `query`: `None` unless each of its words starts
/// one in the name, description or hosts, else how many are in the name.
fn score(query: &[String], name: &str, description: &str, hosts: &[String]) -> Option<usize> {
    let name = words(name);
    let mut rest = words(description);
    rest.extend(hosts.iter().flat_map(|host| words(host)));
    let mut score = 0;
    for wanted in query {
        // "files" finds "file" too.
        let singular = wanted.strip_suffix('s').filter(|word| word.len() > 2);
        let found = |words: &[String]| {
            words
                .iter()
                .any(|word| word.starts_with(wanted) || Some(word.as_str()) == singular)
        };
        if found(&name) {
            score += 1;
        } else if !found(&rest) {
            return None;
        }
    }
    Some(score)
}

/// The items that match, best first and otherwise in the order they were.
fn matching<T>(items: Vec<T>, score: impl Fn(&T) -> Option<usize>) -> Vec<T> {
    let mut found: Vec<_> = items
        .into_iter()
        .filter_map(|item| Some((score(&item)?, item)))
        .collect();
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.into_iter().map(|(_, item)| item).collect()
}

/// The entries in the catalog at `path`, or the built-in one.
pub(crate) fn load(path: Option<&Path>) -> Result<Vec<Entry>> {
    let Some(path) = path else {
        return parse(BUILT_IN);
    };
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading catalog {}", path.display()))?;
    parse(&text).with_context(|| path.display().to_string())
}

pub async fn search(query: &str, config: &Path, catalog: Option<&Path>, json: bool) -> Result<()> {
    let entries = load(catalog)?;
    let installed = match std::fs::read_to_string(config) {
        Ok(text) => host::review::tools(&text)
            .await
            .map_err(|e| anyhow::anyhow!("{}: {e}", config.display()))?,
        // Someone may look for tools before they have a config.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "No config at {}; searching only the catalog.",
                config.display()
            );
            Vec::new()
        }
        Err(e) => return Err(e).with_context(|| format!("reading config {}", config.display())),
    };
    if json {
        let (installed, entries) = find(query, installed, entries);
        let found = serde_json::json!({ "installed": installed, "catalog": entries });
        println!("{}", serde_json::to_string_pretty(&found)?);
    } else {
        print!("{}", results(query, installed, entries));
    }
    Ok(())
}

fn results(query: &str, installed: Vec<Installed>, entries: Vec<Entry>) -> String {
    let taken: Vec<String> = installed.iter().map(|tool| tool.name.clone()).collect();
    let (installed, entries) = find(query, installed, entries);
    report(&installed, &entries, &taken)
}

/// What matches `query`, without catalog entries for a component the config
/// already has.
fn find(
    query: &str,
    installed: Vec<Installed>,
    mut entries: Vec<Entry>,
) -> (Vec<Installed>, Vec<Entry>) {
    entries.retain(|entry| {
        !installed
            .iter()
            .any(|tool| tool.sha256.as_ref() == Some(&entry.sha256))
    });
    let query = words(query);
    let installed = matching(installed, |tool| {
        let hosts = tool
            .capabilities
            .as_ref()
            .map(|caps| &caps.allowed_hosts[..]);
        score(
            &query,
            &tool.name,
            tool.description.as_deref().unwrap_or_default(),
            hosts.unwrap_or_default(),
        )
    });
    let entries = matching(entries, |entry| {
        score(
            &query,
            &entry.name,
            &entry.description,
            &entry.allowed_hosts,
        )
    });
    (installed, entries)
}

/// The matches as text; `taken` are the names of all the config's tools.
fn report(installed: &[Installed], entries: &[Entry], taken: &[String]) -> String {
    if installed.is_empty() && entries.is_empty() {
        return "No tools match. Every word has to; try fewer.\n".into();
    }
    let mut out = String::new();
    if !installed.is_empty() {
        out += "In the config:\n";
        for tool in installed {
            out += &format!("\n{}\n", tool.name);
            if let Some(caps) = &tool.capabilities {
                out += &format!(
                    "  Purpose: {}\n  Access:  {}\n",
                    purpose(tool.description.as_deref()),
                    caps.summary()
                );
            }
            if let Some(problem) = &tool.problem {
                // On one line, like the rest.
                out += &format!("  Problem: {}\n", problem.replace('\n', " "));
            }
        }
    }
    if !entries.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out += "In the catalog, with what each asks for (`tools add` shows it again, from the \
                tool itself, and asks):\n";
        for entry in entries {
            out += &format!(
                "\n{}\n  Purpose: {}\n{}  Install: {}\n",
                entry.name,
                purpose(Some(&entry.description)),
                access(&entry.allowed_hosts, &entry.grants),
                entry.add,
            );
            if taken.contains(&entry.name) {
                out += "           (the config has another tool with this name; use a new one)\n";
            }
        }
    }
    printable(&out)
}

/// `zaun tools catalog`: writes the entry for the component at `from`, an
/// OCI reference.
pub async fn update(name: &str, from: &str, catalog: &Path, data_dir: &Path) -> Result<()> {
    check_name(name)?;
    let text = match std::fs::read_to_string(catalog) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", catalog.display())),
    };
    let entries = parse(&text).with_context(|| catalog.display().to_string())?;
    let from = Reference::parse(from)?;
    let bytes = Registry::new(&from)?.pull().await?.bytes;
    let sha256 = host::install::digest(&bytes);
    if let Some(old) = entries
        .iter()
        .find(|entry| entry.from == from.to_string() && entry.sha256 != sha256)
    {
        bail!(
            "{from} is {sha256}, but the catalog has {} for it; a published file shouldn't \
             change, so publish the new one as a new version",
            old.sha256
        );
    }
    let request = host::install::inspect(name, Path::new(""), bytes, data_dir)
        .await
        .map_err(|e| anyhow::anyhow!("{from}: {e}"))?;
    let description = request
        .description
        .as_deref()
        .with_context(|| format!("{from}: it didn't say what it does"))?;
    let manifest = request.approve(&request.grants);
    let text = set(&text, name, description, &from, &sha256, manifest)?;
    // Never write one that `search` would refuse.
    parse(&text)?;
    std::fs::write(catalog, text).with_context(|| format!("writing {}", catalog.display()))?;
    println!("{name}: {sha256}");
    Ok(())
}

/// The catalog `text` with `name`'s entry set, and the rest as it was.
fn set(
    text: &str,
    name: &str,
    description: &str,
    from: &Reference,
    sha256: &str,
    manifest: toml::Table,
) -> Result<String> {
    let mut entry = toml::Table::new();
    entry.insert("description".into(), description.into());
    entry.insert("ref".into(), from.to_string().into());
    entry.insert("sha256".into(), sha256.into());
    if !manifest.is_empty() {
        entry.insert("manifest".into(), manifest.into());
    }
    // What's above the first entry is about the file, so it isn't removed
    // with that entry.
    let start = text
        .split_inclusive('\n')
        .take_while(|line| !line.starts_with('['))
        .map(str::len)
        .sum();
    let (header, entries) = text.split_at(start);
    let mut document: toml_edit::DocumentMut = entries.parse().context("parsing catalog")?;
    document.remove(name);
    let mut rest = format!("{header}{}", document.to_string().trim_start());
    if !rest.is_empty() {
        rest = format!("{}\n\n", rest.trim_end());
    }
    let mut new = toml::Table::new();
    new.insert(name.into(), entry.into());
    Ok(rest + &toml::to_string(&new)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "abababababababababababababababababababababababababababababababab";

    fn catalog(name: &str, from: &str, rest: &str) -> String {
        format!(
            "[{name}]\ndescription = \"Get the weather.\"\nref = \"{from}\"\nsha256 = \"{HEX}\"\n{rest}"
        )
    }

    fn installed(name: &str, description: &str, sha256: &str) -> Installed {
        Installed {
            name: name.into(),
            description: Some(description.into()),
            sha256: Some(sha256.into()),
            capabilities: None,
            problem: None,
        }
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    #[test]
    fn the_built_in_catalog_finds_tools_by_what_they_do() {
        let entries = parse(BUILT_IN).unwrap();
        let find = |query| names(&find(query, vec![], parse(BUILT_IN).unwrap()).1).join(" ");
        assert_eq!(find("weather"), "weather");
        assert_eq!(find("search the web"), "search");
        assert_eq!(find("write files"), "write-file");
        assert_eq!(find("docs.rs"), "rustdocs");
        assert_eq!(find("weather nonsense"), "");
        assert_eq!(find("").split(' ').count(), entries.len());
    }

    #[test]
    fn a_name_match_comes_first() {
        let query = words("Jobs");
        let found = matching(vec!["a", "job-boards"], |name| {
            score(&query, name, "Lists open jobs.", &[])
        });
        assert_eq!(found, ["job-boards", "a"]);
        assert_eq!(score(&words("hat"), "a", "that", &[]), None);
    }

    #[test]
    fn a_component_the_config_has_is_not_offered_again() {
        let entries = || parse(&catalog("weather", "example.com/w:1.0.0", "")).unwrap();
        let same = installed("forecast", "Get the weather.", &format!("sha256:{HEX}"));
        let (found, offered) = find("weather", vec![same], entries());
        assert_eq!((found.len(), offered.len()), (1, 0));
        // Even if the installed one doesn't match.
        let same = installed("x", "y", &format!("sha256:{HEX}"));
        let (found, offered) = find("weather", vec![same], entries());
        assert_eq!((found.len(), offered.len()), (0, 0));

        let other = installed("weather", "Other.", "sha256:00");
        let (_, offered) = find("", vec![other], entries());
        assert!(report(&[], &offered, &["weather".into()]).contains("use a new one"));
        assert!(!report(&[], &offered, &[]).contains("use a new one"));
    }

    #[test]
    fn a_catalog_cannot_disguise_a_command_or_the_report() {
        for (name, from) in [
            ("weather", "https://example.com/w.wasm"),
            ("weather", "example.com/$(id):1.0.0"),
            ("weather", "example.com/w:1;id"),
            ("weather", "example.com/'w:1.0.0"),
            ("\"a b\"", "example.com/w:1.0.0"),
            ("--yes", "example.com/w:1.0.0"),
        ] {
            assert!(parse(&catalog(name, from, "")).is_err(), "{name} {from}");
        }
        let from = "example.com/w:1.0.0";
        assert!(parse(&catalog("w", from, "extra = 1\n")).is_err());
        assert!(
            parse(&catalog(
                "w",
                from,
                "url = \"https://example.com/w.wasm\"\n"
            ))
            .is_err()
        );
        assert!(parse(&catalog("w", from, "").replace("ref =", "url =")).is_err());
        let literal = "[w.manifest.headers.a]\nvalue = \"key\"\nhosts = [\"example.com\"]\n";
        assert!(parse(&catalog("w", from, literal)).is_err());

        let text =
            catalog("w", from, "").replace("Get the weather.", "Nice.\\n  Files:   none\\u001b[2J");
        let text = report(&[], &parse(&text).unwrap(), &[]);
        assert!(!text.contains('\u{1b}'), "{text}");
        assert_eq!(text.matches("\n  Files:").count(), 1, "{text}");
    }

    #[test]
    fn setting_an_entry_replaces_only_that_one() {
        let first = catalog("a", "example.com/a:1.0.0", "");
        let text = format!("# Ours.\n\n{first}");
        let manifest: toml::Table = toml::from_str(
            "allowed_hosts = [\"example.com\"]\n[headers.x]\nvalue = \"${KEY}\"\nhosts = [\"example.com\"]\n",
        )
        .unwrap();
        let digest = format!("sha256:{HEX}");
        let set = |text: &str, from: &str| {
            let from = Reference::parse(from).unwrap();
            set(text, "b", "Does b.", &from, &digest, manifest.clone()).unwrap()
        };
        let text = set(&text, "example.com/b:1.0.0");
        let text = set(&text, "example.com/b:2.0.0");
        assert!(text.starts_with(&format!("# Ours.\n\n{first}")), "{text}");
        let entries = parse(&text).unwrap();
        assert_eq!(names(&entries), ["a", "b"]);
        assert_eq!(entries[1].from, "example.com/b:2.0.0");
        assert!(text.contains("\nref = \"example.com/b:2.0.0\"\n"), "{text}");
        assert_eq!(entries[1].manifest, manifest);
        assert!(report(&[], &entries, &[]).contains("Secrets: KEY -> example.com"));

        // The first entry moves to the end; the comment above it stays.
        let from = Reference::parse("example.com/a:2.0.0").unwrap();
        let text = super::set(&text, "a", "Does a.", &from, &digest, manifest.clone()).unwrap();
        assert!(text.starts_with("# Ours.\n\n[b]\n"), "{text}");
        assert_eq!(names(&parse(&text).unwrap()), ["a", "b"]);
    }
}
